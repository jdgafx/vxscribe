//! Background job runner: Transcribe (STT) -> Summarize (LLM notes + smart name) -> local
//! meeting folder in the Drive publisher's layout. Jobs live in SQLite, so a crash resumes.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use serde::Deserialize;
use uuid::Uuid;
use vx_core::{
    ChannelLayout, JobKind, JobStatus, LlmProvider, MeetingRecord, MeetingStatus, PipelineJob,
    PublishBundle, SttProvider, SttRequest, Transcript, VxError, VxResult,
};
use vx_providers::MeetingNotesGenerator;

use crate::server::AppState;

const IDLE_POLL: Duration = Duration::from_secs(2);

#[derive(Deserialize, Default)]
struct TranscribePayload {
    layout: Option<ChannelLayout>,
}

pub struct Pipeline {
    pub state: Arc<AppState>,
    /// Fixed providers (tests). `None` builds one from the current config for every job, so a
    /// new default chosen in Settings applies to the next recording without a restart.
    pub stt: Option<Arc<dyn SttProvider>>,
    pub llm: Option<Arc<dyn LlmProvider>>,
}

impl Pipeline {
    pub fn stt(&self) -> Arc<dyn SttProvider> {
        self.stt.clone().unwrap_or_else(|| {
            let c = self.state.config.read().unwrap();
            Arc::new(vx_providers::SttRouter::new(
                c.default_stt_vendor,
                c.default_stt_model.clone(),
            ))
        })
    }

    pub fn llm(&self) -> Arc<dyn LlmProvider> {
        self.llm.clone().unwrap_or_else(|| {
            let c = self.state.config.read().unwrap();
            Arc::new(vx_providers::LlmRouter::new(
                c.default_llm_vendor,
                c.default_llm_model.clone(),
            ))
        })
    }

    /// Local finished meetings, mirroring the Drive root (`<root>/<meeting>/...`, `INDEX.md`).
    pub fn meetings_root(&self) -> std::path::PathBuf {
        self.state.paths.data_dir.join("meetings")
    }

    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                match self.run_next().await {
                    Ok(true) => {}
                    Ok(false) => tokio::time::sleep(IDLE_POLL).await,
                    Err(err) => {
                        tracing::error!(error = %err, "job queue unavailable");
                        tokio::time::sleep(IDLE_POLL).await;
                    }
                }
            }
        })
    }

    /// Run one queued job. Returns `false` when the queue is empty.
    pub async fn run_next(&self) -> VxResult<bool> {
        let Some(job) = self.state.db.claim_next_job()? else {
            return Ok(false);
        };
        let result = match job.kind {
            JobKind::Transcribe => self.transcribe(&job).await,
            JobKind::Summarize => self.summarize(&job).await,
            _ => Err(VxError::NotImplemented {
                subsystem: "vx-app pipeline",
                feature: "job kind",
            }),
        };
        let Err(err) = result else {
            self.state.db.complete_job(job.id, None, false)?;
            return Ok(true);
        };
        let message = err.to_string();
        // Bad input never fixes itself; network, provider and credential errors may.
        let retry = !matches!(
            err,
            VxError::InvalidInput(_) | VxError::NotImplemented { .. }
        );
        let status = self.state.db.complete_job(job.id, Some(&message), retry)?;
        let will_retry = status == JobStatus::Queued;
        tracing::error!(job_id = %job.id, kind = job.kind.as_str(), attempt = job.attempts, will_retry, error = %message, "job failed");
        if let Some(mut meeting) = self.meeting_opt(&job)? {
            if will_retry {
                meeting.error_message = Some(format!(
                    "attempt {} of {} failed, will retry: {message}",
                    job.attempts, job.max_attempts
                ));
            } else {
                meeting.status = MeetingStatus::Failed;
                meeting.error_message = Some(message);
            }
            meeting.updated_at = Utc::now();
            self.state.db.upsert_meeting(&meeting)?;
        }
        Ok(true)
    }

    fn meeting_opt(&self, job: &PipelineJob) -> VxResult<Option<MeetingRecord>> {
        match job.meeting_id {
            Some(id) => self.state.db.get_meeting(id),
            None => Ok(None),
        }
    }

    fn meeting(&self, job: &PipelineJob) -> VxResult<MeetingRecord> {
        self.meeting_opt(job)?
            .ok_or_else(|| VxError::InvalidInput(format!("job {} has no meeting", job.id)))
    }

    fn save(&self, meeting: &mut MeetingRecord, status: MeetingStatus) -> VxResult<()> {
        meeting.status = status;
        meeting.updated_at = Utc::now();
        self.state.db.upsert_meeting(meeting)
    }

    async fn transcribe(&self, job: &PipelineJob) -> VxResult<()> {
        let mut meeting = self.meeting(job)?;
        let (audio_path, format) = match (&meeting.audio_path, meeting.audio_format) {
            (Some(p), Some(f)) => (p.clone(), f),
            _ => {
                return Err(VxError::InvalidInput(
                    "meeting has no audio file or format".into(),
                ));
            }
        };
        let layout = serde_json::from_str::<TranscribePayload>(&job.payload_json)
            .unwrap_or_default()
            .layout
            .unwrap_or(ChannelLayout::MonoExternal);
        self.save(&mut meeting, MeetingStatus::Transcribing)?;
        let mut transcript = self
            .stt()
            .transcribe(SttRequest {
                audio_path,
                format,
                layout,
                model_id: None,
                language: None,
                enable_diarization: true,
                enable_multichannel: layout == ChannelLayout::StereoMicLeftMonitorRight,
                keyterms: Vec::new(),
            })
            .await?;
        let (window, jaccard) = {
            let config = self.state.config.read().unwrap();
            (config.bleed_window_sec, config.bleed_jaccard)
        };
        let dropped = vx_core::dedupe_mic_bleed(&mut transcript, window, jaccard);
        if dropped > 0 {
            tracing::info!(meeting_id = %meeting.id, dropped, "removed mic segments duplicating monitor speech");
        }
        meeting.transcript_json = Some(serde_json::to_string_pretty(&transcript)?);
        self.save(&mut meeting, MeetingStatus::Summarizing)?;
        enqueue(&self.state.db, meeting.id, JobKind::Summarize, "{}".into())
    }

    async fn summarize(&self, job: &PipelineJob) -> VxResult<()> {
        let mut meeting = self.meeting(job)?;
        let transcript_json = meeting
            .transcript_json
            .clone()
            .ok_or_else(|| VxError::InvalidInput("meeting has no transcript".into()))?;
        let transcript: Transcript = serde_json::from_str(&transcript_json)?;
        if transcript.full_text.trim().is_empty() {
            return Err(VxError::InvalidInput(
                "transcript is empty; nothing to summarize".into(),
            ));
        }
        let notes = self
            .llm()
            .generate_meeting_notes(&transcript, None, None)
            .await?;
        let bundle = PublishBundle {
            meeting_id: meeting.id,
            account_id: Uuid::nil(), // local only; Drive routing picks the account later
            folder_name: notes.folder_name.clone(),
            summary_md: notes.markdown_body.clone(),
            transcript_md: MeetingNotesGenerator::render_transcript_markdown_with_notes(
                &transcript,
                &notes,
            ),
            transcript_json,
            recording_path: meeting
                .audio_path
                .clone()
                .ok_or_else(|| VxError::InvalidInput("meeting has no audio file".into()))?,
            recording_format: meeting
                .audio_format
                .ok_or_else(|| VxError::InvalidInput("meeting has no audio format".into()))?,
        };
        let root = self.meetings_root();
        let dir = tokio::task::spawn_blocking(move || {
            vx_cloud::write_local_meeting_folder(&root, &bundle)
        })
        .await
        .map_err(|e| VxError::Io(std::io::Error::other(e)))??;
        tracing::info!(meeting_id = %meeting.id, folder = %dir.display(), "meeting folder written");
        meeting.title = notes.title;
        meeting.folder_name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
        meeting.summary_md = Some(notes.markdown_body);
        meeting.error_message = None;
        meeting.ended_at.get_or_insert_with(Utc::now);
        self.save(&mut meeting, MeetingStatus::Completed)
    }
}

pub fn enqueue(
    db: &vx_core::Database,
    meeting_id: Uuid,
    kind: JobKind,
    payload_json: String,
) -> VxResult<()> {
    let now = Utc::now();
    db.enqueue_job(&PipelineJob {
        id: Uuid::new_v4(),
        meeting_id: Some(meeting_id),
        kind,
        status: JobStatus::Queued,
        attempts: 0,
        max_attempts: 3,
        payload_json,
        last_error: None,
        created_at: now,
        updated_at: now,
    })
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use vx_core::{
        CalendarEvent, LlmRequest, LlmResponse, MeetingNotes, ProviderVendor, TranscriptSegment,
    };

    use super::*;
    use crate::{recording, test_support};

    struct FakeStt;

    #[async_trait]
    impl SttProvider for FakeStt {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::Deepgram
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn transcribe(&self, request: SttRequest) -> VxResult<Transcript> {
            assert!(request.enable_multichannel);
            let text = "We launch the receptionist on Tuesday.".to_string();
            Ok(Transcript {
                provider: ProviderVendor::Deepgram,
                model_id: "fake".into(),
                language: Some("en".into()),
                duration_sec: 1.0,
                segments: vec![TranscriptSegment {
                    index: 0,
                    start_sec: 0.0,
                    end_sec: 1.0,
                    channel: Some(1),
                    speaker_id: "Speaker 1".into(),
                    speaker_name: None,
                    text: text.clone(),
                    confidence: Some(0.9),
                }],
                full_text: text,
                created_at: Utc::now(),
            })
        }
    }

    struct FakeLlm;

    #[async_trait]
    impl LlmProvider for FakeLlm {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::OpenRouter
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn complete(&self, _request: LlmRequest) -> VxResult<LlmResponse> {
            Ok(LlmResponse {
                provider: ProviderVendor::OpenRouter,
                model_id: "fake".into(),
                content: serde_json::json!({
                    "title": "Receptionist Launch",
                    "executive_summary": "Launch is Tuesday.",
                    "folder_name": "Receptionist Launch Date",
                    "key_decisions": ["Launch Tuesday"],
                    "action_items": [],
                    "key_facts_numbers": [],
                    "open_questions_followups": [],
                    "speaker_map": []
                })
                .to_string(),
                input_tokens: None,
                output_tokens: None,
            })
        }
        async fn generate_meeting_notes(
            &self,
            transcript: &Transcript,
            calendar_event: Option<&CalendarEvent>,
            model_override: Option<&str>,
        ) -> VxResult<MeetingNotes> {
            MeetingNotesGenerator::generate(self, transcript, calendar_event, model_override).await
        }
    }

    #[tokio::test]
    async fn stop_recording_runs_to_a_finished_local_folder() {
        let (state, root) = test_support::test_state();
        recording::start_recording(&state).await.unwrap();
        let meeting = recording::stop_recording(&state).await.unwrap();
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(FakeStt)),
            llm: Some(Arc::new(FakeLlm)),
        };
        assert!(pipeline.run_next().await.unwrap()); // transcribe
        assert!(pipeline.run_next().await.unwrap()); // summarize
        assert!(!pipeline.run_next().await.unwrap());

        let done = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(
            done.status,
            MeetingStatus::Completed,
            "{:?}",
            done.error_message
        );
        assert_eq!(done.title, "Receptionist Launch");
        let folder = done.folder_name.unwrap();
        assert!(folder.ends_with("Receptionist Launch Date"), "{folder}");
        let dir = pipeline.meetings_root().join(&folder);
        for f in [
            "01_Summary_and_Notes.md",
            "02_Transcript.md",
            "03_Transcript.json",
            "04_Recording.opus",
        ] {
            assert!(dir.join(f).is_file(), "missing {f}");
        }
        assert!(pipeline.meetings_root().join("INDEX.md").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Fails like a provider outage (retryable), never succeeds.
    struct DownStt;

    #[async_trait]
    impl SttProvider for DownStt {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::Deepgram
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn transcribe(&self, _request: SttRequest) -> VxResult<Transcript> {
            Err(VxError::Provider {
                provider: "deepgram".into(),
                detail: "provider returned HTTP 503".into(),
            })
        }
    }

    #[tokio::test]
    async fn provider_outage_is_retried_not_failed() {
        let (state, root) = test_support::test_state();
        recording::start_recording(&state).await.unwrap();
        let meeting = recording::stop_recording(&state).await.unwrap();
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(DownStt)),
            llm: Some(Arc::new(FakeLlm)),
        };
        assert!(pipeline.run_next().await.unwrap());
        let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_ne!(m.status, MeetingStatus::Failed);
        assert!(m.error_message.unwrap().contains("will retry"));
        assert!(!pipeline.run_next().await.unwrap(), "backoff not elapsed");
        let later = Utc::now() + chrono::Duration::hours(1);
        let retry = state
            .db
            .claim_next_job_at(later)
            .unwrap()
            .expect("requeued");
        assert_eq!((retry.kind, retry.attempts), (JobKind::Transcribe, 2));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn stt_failure_marks_meeting_failed() {
        let (state, root) = test_support::test_state();
        let id = Uuid::new_v4();
        let mut m = crate::recording::new_meeting(
            id,
            "x".into(),
            "upload".into(),
            vx_core::AccountProfile::Personal,
            Utc::now(),
        );
        m.status = MeetingStatus::Captured; // no audio file -> transcribe must fail
        state.db.upsert_meeting(&m).unwrap();
        recording::enqueue_transcribe(&state.db, id, ChannelLayout::MonoExternal).unwrap();
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(FakeStt)),
            llm: Some(Arc::new(FakeLlm)),
        };
        assert!(pipeline.run_next().await.unwrap());
        let failed = state.db.get_meeting(id).unwrap().unwrap();
        assert_eq!(failed.status, MeetingStatus::Failed);
        assert!(failed.error_message.is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn next_job_uses_the_default_saved_in_settings() {
        let (state, root) = test_support::test_state();
        let pipeline = Pipeline {
            state: state.clone(),
            stt: None,
            llm: None,
        };
        assert_eq!(pipeline.stt().vendor(), ProviderVendor::Deepgram);
        {
            let mut c = state.config.write().unwrap();
            c.default_stt_vendor = ProviderVendor::Groq;
            c.default_stt_model = "whisper-large-v3-turbo".into();
            c.default_llm_vendor = ProviderVendor::LocalCli;
            c.default_llm_model = "claude".into();
        }
        let stt = pipeline.stt();
        assert_eq!(
            (stt.vendor(), stt.default_model()),
            (ProviderVendor::Groq, "whisper-large-v3-turbo")
        );
        let llm = pipeline.llm();
        assert_eq!(
            (llm.vendor(), llm.default_model()),
            (ProviderVendor::LocalCli, "claude")
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

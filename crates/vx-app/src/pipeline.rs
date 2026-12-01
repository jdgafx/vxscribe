//! Background job runner: Transcribe (STT, calendar match) -> Summarize (LLM notes + smart
//! name, local meeting folder, account routing) -> PublishDrive (same layout in
//! Drive). Jobs live in SQLite, so a crash resumes.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use serde::Deserialize;
use uuid::Uuid;
use vx_core::{
    CalendarEvent, CalendarProvider, ChannelLayout, DrivePublisher, JobKind, JobStatus,
    LlmProvider, MeetingRecord, MeetingStatus, PipelineJob, PublishBundle, SttProvider, SttRequest,
    Transcript, VxError, VxResult,
};
#[cfg(test)]
use vx_providers::MeetingNotesGenerator;

use crate::server::AppState;

const IDLE_POLL: Duration = Duration::from_secs(2);

#[derive(Deserialize, Default)]
struct TranscribePayload {
    layout: Option<ChannelLayout>,
    /// The meeting already has a usable transcript (the extension's live one). This job replaces
    /// it with the prerecorded transcription of the whole file (better words, one diarization
    /// over the whole meeting, so speaker labels never change mid-meeting); if that cannot be
    /// had, the meeting goes on with the transcript it has instead of failing.
    #[serde(default)]
    refine_existing: bool,
    /// Optional per-recording STT vendor override (e.g. `local_whisper` for 1-click tray & auto-record).
    #[serde(default)]
    stt_vendor: Option<vx_core::ProviderVendor>,
    #[serde(default)]
    stt_model: Option<String>,
}

/// Whether a failed refining transcription should keep the existing transcript now. A network
/// outage is retried instead (the job requeues without using an attempt), so the better
/// transcript still comes once the network is back.
fn keep_existing_after(err: &VxError) -> bool {
    !matches!(err, VxError::Provider { detail, .. } if detail == vx_providers::NETWORK_REQUEST_FAILED)
}

#[derive(serde::Serialize, Deserialize, Default)]
struct SummarizePayload {
    calendar_event: Option<CalendarEvent>,
}

/// Longer events (all-day, out-of-office, travel) are blocks, not the meeting being recorded.
const MAX_MEETING_EVENT: chrono::TimeDelta = chrono::TimeDelta::hours(8);

pub struct Pipeline {
    pub state: Arc<AppState>,
    /// Fixed providers (tests). `None` builds one from the current config for every job, so a
    /// new default chosen in Settings applies to the next recording without a restart.
    pub stt: Option<Arc<dyn SttProvider>>,
    pub llm: Option<Arc<dyn LlmProvider>>,
    /// Fixed calendar / Drive (tests). `None` uses the connected accounts' OAuth tokens.
    pub calendar: Option<Arc<dyn CalendarProvider>>,
    pub drive: Option<Arc<dyn DrivePublisher>>,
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

    /// OAuth tokens of the connected accounts, refreshed with the client saved in `secrets.json`.
    fn credentials(&self) -> Arc<dyn vx_cloud::CredentialSource> {
        let mut providers = Vec::new();
        if let Ok(google) = crate::accounts::provider_config("google", &self.state) {
            let mut workspace = google.clone();
            workspace.kind = vx_core::CloudAccountKind::GoogleWorkspace;
            providers.extend([google, workspace]);
        }
        providers.extend(crate::accounts::provider_config("microsoft", &self.state).ok());
        Arc::new(vx_cloud::SecretStoreCredentials::new(
            self.state.paths.clone(),
            providers,
        ))
    }

    fn calendar(&self) -> Arc<dyn CalendarProvider> {
        self.calendar.clone().unwrap_or_else(|| {
            Arc::new(vx_cloud::NativeCalendarAggregator::with_credentials(
                self.credentials(),
            ))
        })
    }

    pub(crate) fn drive(&self) -> Arc<dyn DrivePublisher> {
        self.drive.clone().unwrap_or_else(|| {
            Arc::new(vx_cloud::NativeGoogleDrivePublisher::with_credentials(
                self.credentials(),
            ))
        })
    }

    /// The connected-calendar event this recording overlaps most. A calendar outage never
    /// blocks the transcript; the meeting is then named from the transcript alone.
    async fn calendar_event(&self, meeting: &MeetingRecord) -> Option<CalendarEvent> {
        let start = meeting.started_at;
        let end = meeting.ended_at?.max(start + chrono::TimeDelta::minutes(1));
        let slack = chrono::TimeDelta::minutes(30);
        let accounts = self.state.db.list_accounts().ok()?;
        let calendar = self.calendar();
        let mut best: Option<(i64, CalendarEvent)> = None;
        for account in accounts.iter().filter(|a| a.calendar_enabled) {
            let events = match calendar
                .list_events(account, start - slack, end + slack)
                .await
            {
                Ok(events) => events,
                Err(err) => {
                    tracing::warn!(account_id = %account.id, error = %err, "calendar lookup failed; naming from the transcript only");
                    continue;
                }
            };
            for event in events {
                if event.end_time - event.start_time > MAX_MEETING_EVENT {
                    continue;
                }
                let overlap = (event.end_time.min(end) - event.start_time.max(start)).num_seconds();
                if overlap > 0 && best.as_ref().is_none_or(|(b, _)| overlap > *b) {
                    best = Some((overlap, event));
                }
            }
        }
        best.map(|(_, event)| event)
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
        self.run_job(job).await?;
        Ok(true)
    }

    /// Run one claimed job and record how it ended (done, waiting, retry, failed).
    async fn run_job(&self, job: PipelineJob) -> VxResult<()> {
        let result = match job.kind {
            JobKind::Transcribe => self.transcribe(&job).await,
            JobKind::Summarize => self.summarize(&job).await,
            JobKind::PublishDrive => self.publish(&job).await,
            _ => Err(VxError::NotImplemented {
                subsystem: "vx-app pipeline",
                feature: "job kind",
            }),
        };
        let Err(err) = result else {
            self.state.db.complete_job(job.id, None, false)?;
            return Ok(());
        };
        // A missing key or sign-in: park the job (no attempt used) until one is saved.
        if let VxError::MissingCredential { provider, detail } = &err {
            let name = crate::settings::vendor_label(provider);
            let note = format!(
                "Waiting for the {name} API key ({detail}). Add it in Settings › Providers; this \
                 meeting continues by itself once it is saved."
            );
            self.state.db.hold_job(job.id, &note)?;
            tracing::warn!(job_id = %job.id, kind = job.kind.as_str(), %provider, "job waits for a key");
            if let Some(mut meeting) = self.meeting_opt(&job)? {
                meeting.error_message = Some(note);
                meeting.updated_at = Utc::now();
                self.state.db.upsert_meeting(&meeting)?;
            }
            return Ok(());
        }
        // No words heard: the meeting simply had no speech. Not a failure, nothing to retry.
        if matches!(&err, VxError::Refused(m) if m == vx_providers::stt::NO_SPEECH) {
            self.state.db.complete_job(job.id, None, false)?;
            tracing::info!(job_id = %job.id, kind = job.kind.as_str(), "no speech heard; meeting kept as no-speech");
            if let Some(mut meeting) = self.meeting_opt(&job)? {
                meeting.status = MeetingStatus::NoSpeech;
                meeting.error_message = Some(vx_providers::stt::NO_SPEECH.into());
                meeting.updated_at = Utc::now();
                self.state.db.upsert_meeting(&meeting)?;
            }
            return Ok(());
        }
        // No answer at all from the provider: the network is down, not the recording or the provider.
        // Keep retrying without using up attempts, so a long outage ends transcribed, not Failed.
        if let VxError::Provider { provider, detail } = &err
            && detail == vx_providers::NETWORK_REQUEST_FAILED
        {
            let note = format!(
                "Cannot reach {provider} ({detail}). The recording is saved; this retries every minute \
                 and continues by itself once the network is back."
            );
            self.state.db.requeue_after_outage(job.id, &note)?;
            tracing::warn!(job_id = %job.id, kind = job.kind.as_str(), %provider, "provider unreachable; job requeued without using an attempt");
            if let Some(mut meeting) = self.meeting_opt(&job)? {
                meeting.error_message = Some(note);
                meeting.updated_at = Utc::now();
                self.state.db.upsert_meeting(&meeting)?;
            }
            return Ok(());
        }
        let message = err.to_string();
        // Bad input never fixes itself; network and provider errors may.
        let retry = !matches!(
            err,
            VxError::InvalidInput(_) | VxError::Refused(_) | VxError::NotImplemented { .. }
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
        Ok(())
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
        let payload =
            serde_json::from_str::<TranscribePayload>(&job.payload_json).unwrap_or_default();
        let layout = payload.layout.unwrap_or(ChannelLayout::MonoExternal);
        self.save(&mut meeting, MeetingStatus::Transcribing)?;
        // Thinking out loud is not a meeting: a calendar block at that hour must not rename it
        // or add invitees.
        let calendar_event = if is_think_out_loud(&meeting.source) {
            None
        } else {
            self.calendar_event(&meeting).await
        };
        if let Some(event) = &calendar_event {
            tracing::info!(meeting_id = %meeting.id, event_id = %event.external_id, "matched calendar event");
        }
        meeting.calendar_event_id = calendar_event.as_ref().map(|e| e.external_id.clone());
        let stt_provider: Arc<dyn SttProvider> = if self.stt.is_some() {
            self.stt()
        } else if let Some(vendor) = payload.stt_vendor {
            let model = payload.stt_model.clone().unwrap_or_else(|| {
                let c = self.state.config.read().unwrap();
                if c.default_stt_vendor == vendor {
                    c.default_stt_model.clone()
                } else {
                    crate::settings::default_stt_model_for(vendor)
                        .unwrap_or("small.en")
                        .to_owned()
                }
            });
            Arc::new(vx_providers::SttRouter::new(vendor, model))
        } else {
            self.stt()
        };
        let result = stt_provider
            .transcribe(SttRequest {
                audio_path,
                format,
                layout,
                model_id: None,
                language: None,
                enable_diarization: true,
                enable_multichannel: layout == ChannelLayout::StereoMicLeftMonitorRight,
                keyterms: calendar_event
                    .as_ref()
                    .map(vx_providers::stt::keyterms_for_calendar)
                    .unwrap_or_default(),
            })
            .await;
        let mut transcript = match result {
            Ok(t) => t,
            Err(err)
                if payload.refine_existing
                    && meeting.transcript_json.is_some()
                    && keep_existing_after(&err) =>
            {
                tracing::warn!(meeting_id = %meeting.id, error = %err, "prerecorded transcription failed; keeping the live transcript");
                self.save(&mut meeting, MeetingStatus::Summarizing)?;
                let payload = serde_json::to_string(&SummarizePayload { calendar_event })?;
                return enqueue(&self.state.db, meeting.id, JobKind::Summarize, payload);
            }
            Err(err) => return Err(err),
        };
        // Refining the live transcript: keep any live line the prerecorded pass left out.
        if payload.refine_existing
            && let Some(live) = meeting
                .transcript_json
                .as_deref()
                .and_then(|j| serde_json::from_str::<Transcript>(j).ok())
        {
            let added = vx_core::fill_from_live(&mut transcript, &live);
            if added > 0 {
                tracing::info!(meeting_id = %meeting.id, added, "kept live transcript lines the prerecorded pass left out");
            }
        }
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
        let payload = serde_json::to_string(&SummarizePayload { calendar_event })?;
        enqueue(&self.state.db, meeting.id, JobKind::Summarize, payload)
    }

    async fn summarize(&self, job: &PipelineJob) -> VxResult<()> {
        let mut meeting = self.meeting(job)?;
        let transcript_json = meeting
            .transcript_json
            .clone()
            .ok_or_else(|| VxError::InvalidInput("meeting has no transcript".into()))?;
        let transcript: Transcript = serde_json::from_str(&transcript_json)?;
        if transcript.full_text.trim().is_empty() {
            return Err(VxError::Refused(vx_providers::stt::NO_SPEECH.into()));
        }
        if is_think_out_loud(&meeting.source) {
            return self
                .summarize_think(meeting, transcript, transcript_json)
                .await;
        }
        let calendar_event = serde_json::from_str::<SummarizePayload>(&job.payload_json)
            .unwrap_or_default()
            .calendar_event;
        let host_name = self.state.config.read().unwrap().host_name.clone();
        let notes = self
            .llm()
            .generate_meeting_notes(
                &transcript,
                calendar_event.as_ref(),
                None,
                host_name.as_deref(),
            )
            .await?;
        let accounts = self.state.db.list_accounts()?;
        let route = {
            let c = self.state.config.read().unwrap();
            vx_cloud::AccountRouter::new(c.work_domains.clone(), c.default_profile)
        }
        .resolve(
            &accounts,
            calendar_event.as_ref(),
            meeting.target_account_id,
        );
        tracing::info!(meeting_id = %meeting.id, profile = route.profile.as_str(), reason = %route.reason, "routed meeting");
        let bundle = PublishBundle {
            meeting_id: meeting.id,
            account_id: Uuid::nil(), // local only; Drive routing picks the account later
            // A re-run (crash after the folder was written, or Retry) updates the same local and
            // Drive folder; a new LLM name would orphan the first one.
            folder_name: meeting
                .folder_name
                .clone()
                .unwrap_or_else(|| notes.folder_name.clone()),
            summary_md: notes.markdown_body.clone(),
            transcript_md: transcript_markdown(
                &meeting,
                &transcript,
                &notes.title,
                host_name.as_deref(),
                &notes.speaker_map,
                calendar_event.as_ref(),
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
        meeting.title = notes.title;
        meeting.summary_md = Some(notes.markdown_body);
        self.file_and_route(meeting, bundle, route, &accounts).await
    }

    /// A think-out-loud session: an organized write-up (title, summary, ideas by topic,
    /// decisions, to-dos, open questions, coding tasks) instead of meeting notes. With no notes
    /// model available, the transcript is filed alone with a note saying so.
    async fn summarize_think(
        &self,
        mut meeting: MeetingRecord,
        transcript: Transcript,
        transcript_json: String,
    ) -> VxResult<()> {
        use vx_providers::think;
        let host_name = self.state.config.read().unwrap().host_name.clone();
        let label = vx_providers::transcript_doc::source_label(&meeting.source);
        let duration_sec = meeting
            .duration_ms
            .map(|ms| ms as f64 / 1000.0)
            .unwrap_or(transcript.duration_sec);
        let ctx = think::ThinkContext {
            host_name: host_name.as_deref(),
            started_at: meeting
                .started_at
                .with_timezone(&chrono::Local)
                .fixed_offset(),
            duration_sec,
            source: label,
        };
        let prompt = think_prompt(&self.state.paths);
        let (title, topic, summary_md) = match think::generate(
            &*self.llm(),
            &transcript,
            &prompt,
            &ctx,
        )
        .await
        {
            Ok(w) => {
                tracing::info!(meeting_id = %meeting.id, provider = w.provider.as_str(), model = %w.model_id, "think-out-loud write-up generated");
                (w.title, w.folder_topic, w.markdown)
            }
            Err(err) => match no_notes_model(&err) {
                Some(why) => {
                    tracing::warn!(meeting_id = %meeting.id, %why, "no notes model; filing the think-out-loud transcript without a write-up");
                    let title = format!(
                        "{} {}",
                        vx_providers::transcript_doc::THINK_OUT_LOUD,
                        ctx.started_at.format("%Y-%m-%d %H:%M")
                    );
                    let md = think::transcript_only(&title, &ctx, &why);
                    (title.clone(), title, md)
                }
                None => return Err(err),
            },
        };
        let accounts = self.state.db.list_accounts()?;
        let route = {
            let c = self.state.config.read().unwrap();
            vx_cloud::AccountRouter::new(c.work_domains.clone(), c.default_profile)
        }
        .resolve(&accounts, None, meeting.target_account_id);
        let bundle = PublishBundle {
            meeting_id: meeting.id,
            account_id: Uuid::nil(),
            folder_name: meeting.folder_name.clone().unwrap_or_else(|| {
                vx_providers::notes::safe_folder_name(&meeting.started_at, &topic)
            }),
            summary_md: summary_md.clone(),
            transcript_md: transcript_markdown(
                &meeting,
                &transcript,
                &title,
                host_name.as_deref(),
                &[],
                None,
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
        meeting.title = title;
        meeting.summary_md = Some(summary_md);
        self.file_and_route(meeting, bundle, route, &accounts).await
    }

    /// Write the local meeting folder, then queue the Drive upload to the routed account (or
    /// complete here when no account takes it).
    async fn file_and_route(
        &self,
        mut meeting: MeetingRecord,
        bundle: PublishBundle,
        route: vx_cloud::RouteDecision,
        accounts: &[vx_core::ConnectedAccount],
    ) -> VxResult<()> {
        let root = self.meetings_root();
        let dir = tokio::task::spawn_blocking(move || {
            vx_cloud::write_local_meeting_folder(&root, &bundle)
        })
        .await
        .map_err(|e| VxError::Io(std::io::Error::other(e)))??;
        tracing::info!(meeting_id = %meeting.id, folder = %dir.display(), "meeting folder written");
        meeting.folder_name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
        meeting.ended_at.get_or_insert_with(Utc::now);
        meeting.profile = route.profile;
        meeting.target_account_id = route.target_account_id;
        if meeting.target_account_id.is_none() {
            // Completed, but the message says it stayed here and how to upload it.
            meeting.error_message = Some(local_only_reason(accounts).into());
            return self.save(&mut meeting, MeetingStatus::Completed);
        }
        meeting.error_message = None;
        self.save(&mut meeting, MeetingStatus::Publishing)?;
        enqueue(
            &self.state.db,
            meeting.id,
            JobKind::PublishDrive,
            "{}".into(),
        )
    }

    /// Upload the finished local folder to the routed account's Drive. The publisher finds or
    /// creates every folder and file, so a retry after a crash or a dropped connection never
    /// duplicates anything.
    async fn publish(&self, job: &PipelineJob) -> VxResult<()> {
        let mut meeting = self.meeting(job)?;
        let account_id = meeting
            .target_account_id
            .ok_or_else(|| VxError::InvalidInput("meeting has no target Drive account".into()))?;
        let account = self
            .state
            .db
            .list_accounts()?
            .into_iter()
            .find(|a| a.id == account_id)
            .ok_or_else(|| VxError::InvalidInput("target Drive account is not connected".into()))?;
        let folder_name = meeting
            .folder_name
            .clone()
            .ok_or_else(|| VxError::InvalidInput("meeting has no local folder".into()))?;
        let dir = self.meetings_root().join(&folder_name);
        let read = |name: &str| std::fs::read_to_string(dir.join(name));
        let bundle = PublishBundle {
            meeting_id: meeting.id,
            account_id,
            folder_name,
            summary_md: read("01_Summary_and_Notes.md")?,
            transcript_md: read("02_Transcript.md")?,
            transcript_json: read("03_Transcript.json")?,
            recording_path: meeting
                .audio_path
                .clone()
                .ok_or_else(|| VxError::InvalidInput("meeting has no audio file".into()))?,
            recording_format: meeting
                .audio_format
                .ok_or_else(|| VxError::InvalidInput("meeting has no audio format".into()))?,
        };
        let links = self.drive().publish_meeting(&account, &bundle).await?;
        tracing::info!(meeting_id = %meeting.id, folder = %links.folder_url, "published to Drive");
        meeting.drive_folder_id = Some(links.folder_id);
        meeting.drive_folder_url = Some(links.folder_url);
        meeting.error_message = None;
        self.save(&mut meeting, MeetingStatus::Completed)
    }
}

fn is_think_out_loud(source: &str) -> bool {
    vx_providers::transcript_doc::is_think_out_loud(source)
}

/// The think-out-loud write-up prompt: `<config>/prompts/think-out-loud.md` when it exists (tune
/// it there without a rebuild), else the built-in `crates/vx-providers/prompts/think-out-loud.md`.
pub fn think_prompt(paths: &vx_core::XdgPaths) -> String {
    let custom = paths.config_dir.join("prompts").join("think-out-loud.md");
    match std::fs::read_to_string(&custom) {
        Ok(text) if !text.trim().is_empty() => text,
        _ => vx_providers::think::BUILTIN_PROMPT.to_owned(),
    }
}

/// Why no notes model can be used at all (no key saved, no local CLI installed, a vendor with
/// no chat models), as opposed to one that failed this time and may work on a retry.
fn no_notes_model(err: &VxError) -> Option<String> {
    match err {
        VxError::MissingCredential { provider, detail } => Some(format!(
            "No write-up was made: no {} API key is configured for the notes model ({detail}).",
            crate::settings::vendor_label(provider)
        )),
        VxError::Config(detail) => Some(format!(
            "No write-up was made: the notes model is not available ({detail})."
        )),
        _ => None,
    }
}

/// The header a meeting's transcript gets, and its speaker names.
pub fn transcript_markdown(
    meeting: &MeetingRecord,
    transcript: &Transcript,
    title: &str,
    host_name: Option<&str>,
    speaker_map: &[vx_core::SpeakerMapping],
    calendar_event: Option<&CalendarEvent>,
) -> String {
    render_meeting_transcript(
        meeting,
        transcript,
        title,
        host_name,
        speaker_map,
        calendar_event,
        TranscriptFormat::Markdown,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptFormat {
    Markdown,
    Text,
}

impl TranscriptFormat {
    /// `md` / `markdown` / `txt` / `text`; anything else is refused.
    pub fn parse(value: Option<&str>) -> VxResult<Self> {
        match value.unwrap_or("txt") {
            "md" | "markdown" => Ok(Self::Markdown),
            "txt" | "text" => Ok(Self::Text),
            other => Err(VxError::InvalidInput(format!(
                "unknown format {other:?}: use txt or md"
            ))),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Text => "txt",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Markdown => "text/markdown; charset=utf-8",
            Self::Text => "text/plain; charset=utf-8",
        }
    }
}

/// A meeting's transcript as a document: title, date, duration, participants, then named,
/// timestamped paragraphs (see `vx_providers::transcript_doc`).
pub fn render_meeting_transcript(
    meeting: &MeetingRecord,
    transcript: &Transcript,
    title: &str,
    host_name: Option<&str>,
    speaker_map: &[vx_core::SpeakerMapping],
    calendar_event: Option<&CalendarEvent>,
    format: TranscriptFormat,
) -> String {
    use vx_providers::transcript_doc::{DocHeader, render_markdown, render_text, source_label};
    let mut names: std::collections::HashMap<String, String> = speaker_map
        .iter()
        .map(|m| (m.raw_speaker_id.clone(), m.resolved_name.clone()))
        .collect();
    if is_think_out_loud(&meeting.source) {
        // One person thinking aloud: a voice diarization split in two is still that person.
        let me = host_name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(vx_providers::transcript_doc::DEFAULT_HOST_NAME);
        for segment in &transcript.segments {
            names.insert(segment.speaker_id.clone(), me.to_owned());
        }
    }
    let invited: Vec<String> = calendar_event
        .map(|e| {
            e.attendees
                .iter()
                .map(|a| a.display_name.clone().unwrap_or_else(|| a.email.clone()))
                .collect()
        })
        .unwrap_or_default();
    let header = DocHeader {
        title,
        started_at: meeting
            .started_at
            .with_timezone(&chrono::Local)
            .fixed_offset(),
        duration_sec: meeting
            .duration_ms
            .map(|ms| ms as f64 / 1000.0)
            .unwrap_or(transcript.duration_sec),
        source: source_label(&meeting.source),
        host_name,
        names: &names,
        invited: &invited,
    };
    match format {
        TranscriptFormat::Markdown => render_markdown(transcript, &header),
        TranscriptFormat::Text => render_text(transcript, &header),
    }
}

/// Why a finished meeting stayed on this computer, as the meeting page shows it.
pub fn local_only_reason(accounts: &[vx_core::ConnectedAccount]) -> &'static str {
    if accounts.is_empty() {
        "Saved on this computer only, not uploaded: no Google account is connected. Connect one \
         under Calendar & Drive Accounts, then press Upload to Drive."
    } else {
        "Saved on this computer only, not uploaded: none of the connected accounts uploads to \
         Google Drive. Connect a Google account under Calendar & Drive Accounts, then press \
         Upload to Drive."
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
        CalendarEvent, ConnectedAccount, LlmRequest, LlmResponse, MeetingNotes, ProviderVendor,
        PublishedMeetingLinks, TranscriptSegment,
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
            assert_eq!(
                request.enable_multichannel,
                request.layout == ChannelLayout::StereoMicLeftMonitorRight
            );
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
            host_name: Option<&str>,
        ) -> VxResult<MeetingNotes> {
            MeetingNotesGenerator::generate(
                self,
                transcript,
                calendar_event,
                model_override,
                host_name,
            )
            .await
        }
    }

    /// Deepgram as a clean install has it: no key until one is saved in Settings.
    struct KeyedStt(Arc<AppState>);

    #[async_trait]
    impl SttProvider for KeyedStt {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::Deepgram
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn transcribe(&self, request: SttRequest) -> VxResult<Transcript> {
            let saved = self
                .0
                .secrets
                .read()
                .unwrap()
                .get_api_key("DEEPGRAM_API_KEY")
                .is_some();
            if !saved {
                return Err(VxError::MissingCredential {
                    provider: "deepgram".into(),
                    detail: "API key is not configured".into(),
                });
            }
            FakeStt.transcribe(request).await
        }
    }

    #[tokio::test]
    async fn a_meeting_waits_for_a_missing_key_and_finishes_once_it_is_saved() {
        let (state, root) = test_support::test_state();
        recording::start_recording(&state).await.unwrap();
        let meeting = recording::stop_recording(&state).await.unwrap();
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(KeyedStt(state.clone()))),
            llm: Some(Arc::new(FakeLlm)),
            calendar: None,
            drive: None,
        };
        // More runs than a job has attempts: waiting must not use them up.
        for _ in 0..5 {
            let _ = pipeline.run_next().await.unwrap();
        }
        let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_ne!(m.status, MeetingStatus::Failed, "{:?}", m.error_message);
        let why = m.error_message.unwrap_or_default();
        assert!(
            why.starts_with("Waiting for the Deepgram API key") && why.contains("by itself"),
            "{why}"
        );
        assert!(
            !pipeline.run_next().await.unwrap(),
            "parked, not retried meanwhile"
        );

        // The key is saved in Settings: the meeting continues with no Retry press.
        let req =
            serde_json::json!({ "vendor": "deepgram", "api_key": "dg_made_up_test_key_0001" });
        let _saved = crate::settings::save_key(
            axum::extract::State(state.clone()),
            axum::Extension(crate::auth::Caller::LocalOwner),
            axum::Json(serde_json::from_value(req).unwrap()),
        )
        .await
        .unwrap_or_else(|_| panic!("key not saved"));
        assert!(pipeline.run_next().await.unwrap()); // transcribe
        assert!(pipeline.run_next().await.unwrap()); // summarize
        let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::Completed, "{:?}", m.error_message);
        let _ = std::fs::remove_dir_all(root);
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
            calendar: None,
            drive: None,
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
        let md = std::fs::read_to_string(dir.join("02_Transcript.md")).unwrap();
        assert!(
            md.starts_with("# Receptionist Launch\n\n- **Date:** "),
            "{md}"
        );
        assert!(md.contains("\n- **Duration:** 1 s\n"), "{md}");
        assert!(md.contains("\n- **Participants:** "), "{md}");
        assert!(md.contains("\n## Transcript\n\n**[00:00] "), "{md}");
        assert!(
            md.contains("We launch the receptionist on Tuesday."),
            "{md}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Answers think-out-loud write-up requests (and checks it was sent the think prompt).
    struct ThinkLlm;

    #[async_trait]
    impl LlmProvider for ThinkLlm {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::OpenRouter
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn complete(&self, request: LlmRequest) -> VxResult<LlmResponse> {
            assert!(
                request.messages[0].content.contains("thinking out loud"),
                "a think session must get the write-up prompt"
            );
            Ok(LlmResponse {
                provider: ProviderVendor::OpenRouter,
                model_id: "fake".into(),
                content: serde_json::json!({
                    "title": "Receptionist launch plan",
                    "folder_name": "Receptionist launch plan",
                    "summary": "Thinking through the receptionist launch.",
                    "topics": [{"topic": "Launch", "ideas": ["Launch on Tuesday"]}],
                    "decisions": ["Launch Tuesday"],
                    "todos": ["Tell the team"],
                    "open_questions": [],
                    "coding_tasks": [{"task": "Ship the receptionist", "project": "receptionist"}],
                    "quotes": []
                })
                .to_string(),
                input_tokens: None,
                output_tokens: None,
            })
        }
        async fn generate_meeting_notes(
            &self,
            _: &Transcript,
            _: Option<&CalendarEvent>,
            _: Option<&str>,
            _: Option<&str>,
        ) -> VxResult<MeetingNotes> {
            panic!("a think session must not get meeting notes")
        }
    }

    /// No notes model at all: no key saved.
    struct NoKeyLlm;

    #[async_trait]
    impl LlmProvider for NoKeyLlm {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::OpenRouter
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn complete(&self, _: LlmRequest) -> VxResult<LlmResponse> {
            Err(VxError::MissingCredential {
                provider: "openrouter".into(),
                detail: "API key is not configured".into(),
            })
        }
        async fn generate_meeting_notes(
            &self,
            _: &Transcript,
            _: Option<&CalendarEvent>,
            _: Option<&str>,
            _: Option<&str>,
        ) -> VxResult<MeetingNotes> {
            unreachable!()
        }
    }

    /// A calendar that must never be asked (thinking out loud is not a meeting).
    struct NoCalendar;

    #[async_trait]
    impl CalendarProvider for NoCalendar {
        async fn list_events(
            &self,
            _: &ConnectedAccount,
            _: chrono::DateTime<Utc>,
            _: chrono::DateTime<Utc>,
        ) -> VxResult<Vec<CalendarEvent>> {
            panic!("a think-out-loud session must not be matched to a calendar event")
        }
    }

    #[tokio::test]
    async fn think_out_loud_records_the_mic_only_and_files_a_write_up() {
        let (state, root) = test_support::test_state();
        state.config.write().unwrap().host_name = Some("Chris".into());
        recording::start_think_out_loud(&state).await.unwrap();
        assert!(recording::active_is_think(&state).await);
        let meeting = recording::stop_recording(&state).await.unwrap();
        assert_eq!(meeting.source, "desktop:think");
        let audio = meeting.audio_path.clone().unwrap();
        let (channels, _) =
            vx_audio::verify_encoded_channels(&audio, meeting.audio_format.unwrap(), None, None)
                .unwrap();
        assert_eq!(channels, 1, "microphone only: no speaker-monitor channel");
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(FakeStt)),
            llm: Some(Arc::new(ThinkLlm)),
            calendar: Some(Arc::new(NoCalendar)),
            drive: None,
        };
        let job = state.db.claim_next_job().unwrap().unwrap();
        assert!(job.payload_json.contains("mono"), "{}", job.payload_json);
        pipeline.run_job(job).await.unwrap(); // transcribe
        assert!(pipeline.run_next().await.unwrap()); // write-up
        let done = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(
            done.status,
            MeetingStatus::Completed,
            "{:?}",
            done.error_message
        );
        assert_eq!(done.title, "Receptionist launch plan");
        let dir = pipeline.meetings_root().join(done.folder_name.unwrap());
        let summary = std::fs::read_to_string(dir.join("01_Summary_and_Notes.md")).unwrap();
        for want in [
            "# Receptionist launch plan",
            "**Type:** Think out loud",
            "## To-dos\n\n- [ ] Tell the team",
            "- [ ] **receptionist:** Ship the receptionist",
        ] {
            assert!(summary.contains(want), "missing {want:?}:\n{summary}");
        }
        let transcript = std::fs::read_to_string(dir.join("02_Transcript.md")).unwrap();
        assert!(
            transcript.contains("Think out loud (this computer's microphone)"),
            "{transcript}"
        );
        assert!(
            transcript.contains("] Chris:"),
            "the one voice is the host: {transcript}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn think_out_loud_with_no_notes_model_files_the_transcript_and_says_why() {
        let (state, root) = test_support::test_state();
        recording::start_think_out_loud(&state).await.unwrap();
        let meeting = recording::stop_recording(&state).await.unwrap();
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(FakeStt)),
            llm: Some(Arc::new(NoKeyLlm)),
            calendar: Some(Arc::new(NoCalendar)),
            drive: None,
        };
        assert!(pipeline.run_next().await.unwrap());
        assert!(pipeline.run_next().await.unwrap());
        assert!(!pipeline.run_next().await.unwrap(), "not parked or retried");
        let done = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(done.status, MeetingStatus::Completed);
        let folder = done.folder_name.clone().unwrap();
        let dir = pipeline.meetings_root().join(&folder);
        let summary = std::fs::read_to_string(dir.join("01_Summary_and_Notes.md")).unwrap();
        assert!(summary.contains("## No write-up"), "{summary}");
        assert!(
            summary.contains("no OpenRouter API key is configured"),
            "{summary}"
        );
        assert!(dir.join("02_Transcript.md").is_file());

        // A key is set later: Retry writes it up in the same folder.
        let _ = crate::server::retry_for_test(&state, done.id)
            .await
            .unwrap();
        let pipeline = Pipeline {
            llm: Some(Arc::new(ThinkLlm)),
            ..pipeline
        };
        assert!(pipeline.run_next().await.unwrap());
        let again = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(again.folder_name.as_deref(), Some(folder.as_str()));
        let summary = std::fs::read_to_string(dir.join("01_Summary_and_Notes.md")).unwrap();
        assert!(
            summary.contains("## Decisions\n\n- Launch Tuesday"),
            "{summary}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_think_session_is_published_to_drive_like_any_meeting() {
        let (state, root) = test_support::test_state();
        let personal = personal_account();
        state.db.upsert_account(&personal).unwrap();
        recording::start_think_out_loud(&state).await.unwrap();
        let meeting = recording::stop_recording(&state).await.unwrap();
        let drive = Arc::new(FlakyDrive::default());
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(FakeStt)),
            llm: Some(Arc::new(ThinkLlm)),
            calendar: Some(Arc::new(NoCalendar)),
            drive: Some(drive.clone()),
        };
        assert!(pipeline.run_next().await.unwrap()); // transcribe
        assert!(pipeline.run_next().await.unwrap()); // write-up
        let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::Publishing);
        assert_eq!(m.target_account_id, Some(personal.id));
        let job = state.db.claim_next_job().unwrap().unwrap();
        assert_eq!(job.kind, JobKind::PublishDrive);
        let _ = pipeline.publish(&job).await; // the fake's first call is a dropped connection
        pipeline.publish(&job).await.unwrap();
        let done = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(done.status, MeetingStatus::Completed);
        assert!(done.drive_folder_url.is_some());
        let sent = drive.0.lock().unwrap().last().cloned().unwrap();
        assert!(sent.summary_md.contains("**Type:** Think out loud"));
        assert!(sent.summary_md.contains("## Coding tasks"));
        assert!(
            sent.transcript_md
                .contains("Think out loud (this computer's microphone)")
        );
        assert_eq!(Some(sent.folder_name), done.folder_name);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_think_prompt_can_be_tuned_in_the_config_folder() {
        let (state, root) = test_support::test_state();
        assert_eq!(
            think_prompt(&state.paths),
            vx_providers::think::BUILTIN_PROMPT
        );
        let dir = state.paths.config_dir.join("prompts");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("think-out-loud.md"), "Custom prompt for {host}.").unwrap();
        assert_eq!(think_prompt(&state.paths), "Custom prompt for {host}.");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A meeting that already has its live transcript, with a refining Transcribe job queued (what
    /// a finished extension meeting gets).
    fn meeting_with_live_transcript(state: &AppState, root: &std::path::Path) -> Uuid {
        let id = Uuid::new_v4();
        let audio = root.join(format!("{id}.flac"));
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(&audio, b"audio").unwrap();
        let mut m = crate::recording::new_meeting(
            id,
            "Standup".into(),
            "chrome-extension:meeting".into(),
            vx_core::AccountProfile::Personal,
            Utc::now(),
        );
        m.status = MeetingStatus::Captured;
        m.audio_path = Some(audio);
        m.audio_format = Some(vx_core::AudioFormat::Flac);
        let live = Transcript {
            provider: ProviderVendor::Deepgram,
            model_id: "nova-3".into(),
            language: Some("en".into()),
            duration_sec: 2.0,
            segments: vec![TranscriptSegment {
                index: 0,
                start_sec: 0.0,
                end_sec: 1.0,
                channel: Some(0),
                speaker_id: "Channel 0".into(),
                speaker_name: None,
                text: "Live words.".into(),
                confidence: None,
            }],
            full_text: "Live words.".into(),
            created_at: Utc::now(),
        };
        m.transcript_json = Some(serde_json::to_string(&live).unwrap());
        state.db.upsert_meeting(&m).unwrap();
        let payload = serde_json::json!({"layout": ChannelLayout::StereoMicLeftMonitorRight, "refine_existing": true});
        enqueue(&state.db, id, JobKind::Transcribe, payload.to_string()).unwrap();
        id
    }

    fn pipeline_with(state: &Arc<AppState>, stt: Arc<dyn SttProvider>) -> Pipeline {
        Pipeline {
            state: state.clone(),
            stt: Some(stt),
            llm: Some(Arc::new(FakeLlm)),
            calendar: None,
            drive: None,
        }
    }

    #[tokio::test]
    async fn the_prerecorded_transcript_replaces_the_live_one() {
        let (state, root) = test_support::test_state();
        let id = meeting_with_live_transcript(&state, &root);
        let pipeline = pipeline_with(&state, Arc::new(FakeStt));
        assert!(pipeline.run_next().await.unwrap());
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::Summarizing);
        let t: Transcript = serde_json::from_str(&m.transcript_json.unwrap()).unwrap();
        assert!(t.full_text.contains("We launch the receptionist"));
        // The prerecorded pass has nothing on the mic channel there: the live mic line is kept.
        let kept = t.segments.iter().find(|s| s.text == "Live words.");
        assert_eq!(kept.map(|s| s.channel), Some(Some(0)), "{t:?}");
        let job = state.db.claim_next_job().unwrap().unwrap();
        assert_eq!(job.kind, JobKind::Summarize);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_failed_or_empty_prerecorded_transcript_keeps_the_live_one_and_goes_on_to_notes() {
        let stts: [Arc<dyn SttProvider>; 2] = [Arc::new(DownStt), Arc::new(SilentStt)];
        for stt in stts {
            let (state, root) = test_support::test_state();
            let id = meeting_with_live_transcript(&state, &root);
            let pipeline = pipeline_with(&state, stt);
            assert!(pipeline.run_next().await.unwrap());
            let m = state.db.get_meeting(id).unwrap().unwrap();
            assert_eq!(
                m.status,
                MeetingStatus::Summarizing,
                "{:?}",
                m.error_message
            );
            assert!(m.transcript_json.unwrap().contains("Live words."));
            let job = state.db.claim_next_job().unwrap().unwrap();
            assert_eq!(
                job.kind,
                JobKind::Summarize,
                "notes are next; no transcription retry"
            );
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn offline_the_prerecorded_transcription_waits_for_the_network_instead_of_settling() {
        let (state, root) = test_support::test_state();
        let id = meeting_with_live_transcript(&state, &root);
        let pipeline = pipeline_with(
            &state,
            Arc::new(OfflineStt(std::sync::atomic::AtomicUsize::new(0), 1)),
        );
        assert!(pipeline.run_next().await.unwrap());
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert!(
            m.transcript_json.unwrap().contains("Live words."),
            "the live transcript stays readable"
        );
        assert_ne!(m.status, MeetingStatus::Summarizing);
        let later = Utc::now() + chrono::Duration::minutes(5);
        let retry = state.db.claim_next_job_at(later).unwrap().unwrap();
        assert_eq!(retry.kind, JobKind::Transcribe);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Records the notes system prompt, then answers like [`FakeLlm`].
    struct PromptLlm(std::sync::Mutex<Vec<String>>);

    #[async_trait]
    impl LlmProvider for PromptLlm {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::OpenRouter
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn complete(&self, request: LlmRequest) -> VxResult<LlmResponse> {
            self.0
                .lock()
                .unwrap()
                .push(request.messages[0].content.clone());
            FakeLlm.complete(request).await
        }
        async fn generate_meeting_notes(
            &self,
            transcript: &Transcript,
            calendar_event: Option<&CalendarEvent>,
            model_override: Option<&str>,
            host_name: Option<&str>,
        ) -> VxResult<MeetingNotes> {
            MeetingNotesGenerator::generate(
                self,
                transcript,
                calendar_event,
                model_override,
                host_name,
            )
            .await
        }
    }

    /// The name saved in Settings is the one the notes prompt uses for the person recording.
    #[tokio::test]
    async fn notes_name_the_host_from_settings() {
        let (state, root) = test_support::test_state();
        state.config.write().unwrap().host_name = Some("Sam".into());
        recording::start_recording(&state).await.unwrap();
        recording::stop_recording(&state).await.unwrap();
        let llm = Arc::new(PromptLlm(Default::default()));
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(FakeStt)),
            llm: Some(llm.clone()),
            calendar: None,
            drive: None,
        };
        assert!(pipeline.run_next().await.unwrap()); // transcribe
        assert!(pipeline.run_next().await.unwrap()); // summarize
        let prompts = llm.0.lock().unwrap().clone();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("notes for Sam") && prompts[0].contains("Channel 0 is Sam"));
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
            calendar: None,
            drive: None,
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

    /// Cannot reach the provider at all (offline) for its first `down` calls, then transcribes.
    struct OfflineStt(std::sync::atomic::AtomicUsize, usize);

    #[async_trait]
    impl SttProvider for OfflineStt {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::Deepgram
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn transcribe(&self, request: SttRequest) -> VxResult<Transcript> {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < self.1 {
                return Err(VxError::Provider {
                    provider: "deepgram".into(),
                    detail: vx_providers::NETWORK_REQUEST_FAILED.into(),
                });
            }
            FakeStt.transcribe(request).await
        }
    }

    #[tokio::test]
    async fn a_long_network_outage_never_fails_the_meeting_and_it_finishes_once_back() {
        let (state, root) = test_support::test_state();
        recording::start_recording(&state).await.unwrap();
        let meeting = recording::stop_recording(&state).await.unwrap();
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(OfflineStt(Default::default(), 6))),
            llm: Some(Arc::new(FakeLlm)),
            calendar: None,
            drive: None,
        };
        assert!(pipeline.run_next().await.unwrap());
        assert!(!pipeline.run_next().await.unwrap(), "backoff not elapsed");
        // Twice the attempt limit of unreachable calls, each once its backoff has passed.
        let mut at = Utc::now();
        for call in 1..6 {
            at += chrono::Duration::minutes(2);
            let job = state.db.claim_next_job_at(at).unwrap();
            let job = job.unwrap_or_else(|| panic!("call {call}: the job was not requeued"));
            assert_eq!(job.kind, JobKind::Transcribe);
            pipeline.run_job(job).await.unwrap();
            let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
            assert_ne!(
                m.status,
                MeetingStatus::Failed,
                "call {call}: {:?}",
                m.error_message
            );
            assert!(
                m.error_message
                    .unwrap_or_default()
                    .contains("continues by itself")
            );
        }
        // The network is back: the next try, a minute later, transcribes and the notes follow.
        at += chrono::Duration::minutes(2);
        let job = state
            .db
            .claim_next_job_at(at)
            .unwrap()
            .expect("still queued");
        assert!(job.attempts <= job.max_attempts);
        pipeline.run_job(job).await.unwrap();
        let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert!(
            m.transcript_json.is_some(),
            "{:?} {:?}",
            m.status,
            m.error_message
        );
        // A provider that answers with an error still fails after its attempts (provider_outage_is_retried_not_failed).
        let _ = std::fs::remove_dir_all(root);
    }

    /// Answers like Deepgram when it heard no words.
    struct SilentStt;

    #[async_trait]
    impl SttProvider for SilentStt {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::Deepgram
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn transcribe(&self, _request: SttRequest) -> VxResult<Transcript> {
            Err(VxError::Refused(vx_providers::stt::NO_SPEECH.into()))
        }
    }

    #[tokio::test]
    async fn a_recording_with_no_words_is_kept_as_no_speech_not_failed_and_is_not_retried() {
        let (state, root) = test_support::test_state();
        recording::start_recording(&state).await.unwrap();
        let meeting = recording::stop_recording(&state).await.unwrap();
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(SilentStt)),
            llm: Some(Arc::new(FakeLlm)),
            calendar: None,
            drive: None,
        };
        assert!(pipeline.run_next().await.unwrap());
        let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::NoSpeech);
        assert_eq!(
            m.error_message.as_deref(),
            Some("No speech was heard in this recording.")
        );
        let later = Utc::now() + chrono::Duration::hours(1);
        assert!(
            state.db.claim_next_job_at(later).unwrap().is_none(),
            "no retry queued"
        );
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
            calendar: None,
            drive: None,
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
            calendar: None,
            drive: None,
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
    struct FakeCalendar;

    #[async_trait]
    impl CalendarProvider for FakeCalendar {
        async fn list_events(
            &self,
            account: &ConnectedAccount,
            _start: chrono::DateTime<Utc>,
            _end: chrono::DateTime<Utc>,
        ) -> VxResult<Vec<CalendarEvent>> {
            let now = Utc::now();
            let ev = |id: &str, title: &str, from, to| CalendarEvent {
                external_id: id.into(),
                account_id: account.id,
                profile: account.profile,
                title: title.into(),
                start_time: now + chrono::Duration::minutes(from),
                end_time: now + chrono::Duration::minutes(to),
                organizer_email: Some(account.email.clone()),
                organizer_name: None,
                attendees: vec![],
                meeting_url: None,
                description: None,
            };
            Ok(vec![
                ev("allday", "Out of office", -600, 600), // all-day block: not a meeting
                ev("ev1", "Acme Roofing pilot", -5, 25),
            ])
        }
    }

    /// Records what the notes step was told about the calendar.
    struct CalendarAwareLlm(std::sync::Mutex<Option<String>>);

    #[async_trait]
    impl LlmProvider for CalendarAwareLlm {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::OpenRouter
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn complete(&self, request: LlmRequest) -> VxResult<LlmResponse> {
            FakeLlm.complete(request).await
        }
        async fn generate_meeting_notes(
            &self,
            transcript: &Transcript,
            calendar_event: Option<&CalendarEvent>,
            model_override: Option<&str>,
            host_name: Option<&str>,
        ) -> VxResult<MeetingNotes> {
            *self.0.lock().unwrap() = calendar_event.map(|e| e.title.clone());
            MeetingNotesGenerator::generate(
                self,
                transcript,
                calendar_event,
                model_override,
                host_name,
            )
            .await
        }
    }

    /// First publish dies like a dropped connection; later ones succeed.
    #[derive(Default)]
    struct FlakyDrive(std::sync::Mutex<Vec<PublishBundle>>);

    #[async_trait]
    impl DrivePublisher for FlakyDrive {
        async fn publish_meeting(
            &self,
            account: &ConnectedAccount,
            bundle: &PublishBundle,
        ) -> VxResult<PublishedMeetingLinks> {
            let mut calls = self.0.lock().unwrap();
            calls.push(bundle.clone());
            if calls.len() == 1 {
                return Err(VxError::Cloud {
                    service: "google_drive".into(),
                    detail: "connection reset".into(),
                });
            }
            Ok(PublishedMeetingLinks {
                account_id: account.id,
                folder_id: "F1".into(),
                folder_url: "https://drive.google.com/drive/folders/F1".into(),
                summary_file_id: "a".into(),
                transcript_md_file_id: "b".into(),
                transcript_json_file_id: "c".into(),
                recording_file_id: "d".into(),
                index_file_id: Some("e".into()),
                published_at: Utc::now(),
            })
        }
    }

    /// Names the folder differently on every call, like a real LLM can.
    struct RenamingLlm(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl LlmProvider for RenamingLlm {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::OpenRouter
        }
        fn default_model(&self) -> &str {
            "fake"
        }
        async fn complete(&self, request: LlmRequest) -> VxResult<LlmResponse> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut response = FakeLlm.complete(request).await?;
            response.content = response
                .content
                .replace("Receptionist Launch Date", &format!("Take {n}"));
            Ok(response)
        }
        async fn generate_meeting_notes(
            &self,
            transcript: &Transcript,
            calendar_event: Option<&CalendarEvent>,
            model_override: Option<&str>,
            host_name: Option<&str>,
        ) -> VxResult<MeetingNotes> {
            MeetingNotesGenerator::generate(
                self,
                transcript,
                calendar_event,
                model_override,
                host_name,
            )
            .await
        }
    }

    #[tokio::test]
    async fn summarize_rerun_updates_the_same_folder_instead_of_renaming_it() {
        let (state, root) = test_support::test_state();
        state.db.upsert_account(&personal_account()).unwrap();
        recording::start_recording(&state).await.unwrap();
        let meeting = recording::stop_recording(&state).await.unwrap();
        let drive = Arc::new(FlakyDrive::default());
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(FakeStt)),
            llm: Some(Arc::new(RenamingLlm(Default::default()))),
            calendar: None,
            drive: Some(drive.clone()),
        };
        assert!(pipeline.run_next().await.unwrap()); // transcribe
        assert!(pipeline.run_next().await.unwrap()); // summarize -> "Take 0"
        let first = state
            .db
            .get_meeting(meeting.id)
            .unwrap()
            .unwrap()
            .folder_name;
        assert!(first.as_deref().unwrap().ends_with("Take 0"), "{first:?}");
        // The daemon dies after the folder was written; the Summarize job runs again.
        enqueue(&state.db, meeting.id, JobKind::Summarize, "{}".into()).unwrap();
        let later = Utc::now() + chrono::Duration::hours(1);
        for _ in 0..3 {
            let job = state.db.claim_next_job_at(later).unwrap().expect("job");
            match job.kind {
                JobKind::Summarize => pipeline.summarize(&job).await.unwrap(),
                JobKind::PublishDrive => {
                    let _ = pipeline.publish(&job).await;
                }
                other => panic!("unexpected {other:?}"),
            }
            state.db.complete_job(job.id, None, false).unwrap();
        }
        let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(
            m.folder_name, first,
            "the re-run renamed the meeting folder"
        );
        let dirs: Vec<_> = std::fs::read_dir(pipeline.meetings_root())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .collect();
        assert_eq!(dirs.len(), 1, "one local folder per meeting");
        let calls = drive.0.lock().unwrap();
        assert!(calls.len() >= 2);
        assert!(calls.iter().all(|b| Some(&b.folder_name) == first.as_ref()));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_meeting_with_no_drive_account_says_it_was_not_uploaded_and_why() {
        let (state, root) = test_support::test_state();
        recording::start_recording(&state).await.unwrap();
        let meeting = recording::stop_recording(&state).await.unwrap();
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(FakeStt)),
            llm: Some(Arc::new(FakeLlm)),
            calendar: None,
            drive: None,
        };
        assert!(pipeline.run_next().await.unwrap()); // transcribe
        assert!(pipeline.run_next().await.unwrap()); // summarize
        let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::Completed);
        assert!(m.drive_folder_url.is_none() && m.folder_name.is_some());
        let why = m.error_message.unwrap_or_default();
        assert!(
            why.contains("not uploaded") && why.contains("no Google account is connected"),
            "{why}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    fn personal_account() -> ConnectedAccount {
        ConnectedAccount {
            id: Uuid::new_v4(),
            label: "me@gmail.com".into(),
            email: "me@gmail.com".into(),
            kind: vx_core::CloudAccountKind::GooglePersonal,
            profile: vx_core::AccountProfile::Personal,
            drive_root_folder_id: None,
            drive_root_folder_name: None,
            calendar_enabled: true,
            drive_enabled: true,
            mail_invite_lookup_enabled: false,
            connected_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn meeting_is_named_from_its_calendar_event_and_published_to_the_routed_drive() {
        let (state, root) = test_support::test_state();
        let personal = personal_account();
        state.db.upsert_account(&personal).unwrap();
        recording::start_recording(&state).await.unwrap();
        let meeting = recording::stop_recording(&state).await.unwrap();
        let llm = Arc::new(CalendarAwareLlm(Default::default()));
        let drive = Arc::new(FlakyDrive::default());
        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(FakeStt)),
            llm: Some(llm.clone()),
            calendar: Some(Arc::new(FakeCalendar)),
            drive: Some(drive.clone()),
        };
        assert!(pipeline.run_next().await.unwrap()); // transcribe
        assert!(pipeline.run_next().await.unwrap()); // summarize
        assert_eq!(llm.0.lock().unwrap().as_deref(), Some("Acme Roofing pilot"));
        let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(m.calendar_event_id.as_deref(), Some("ev1"));
        assert_eq!(m.target_account_id, Some(personal.id));
        assert_eq!(m.status, MeetingStatus::Publishing);

        assert!(pipeline.run_next().await.unwrap()); // publish: connection reset
        let m = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_ne!(m.status, MeetingStatus::Failed);
        let later = Utc::now() + chrono::Duration::hours(1);
        let retry = state
            .db
            .claim_next_job_at(later)
            .unwrap()
            .expect("publish requeued");
        assert_eq!((retry.kind, retry.attempts), (JobKind::PublishDrive, 2));
        pipeline.publish(&retry).await.unwrap();
        state.db.complete_job(retry.id, None, false).unwrap();

        let done = state.db.get_meeting(meeting.id).unwrap().unwrap();
        assert_eq!(
            done.status,
            MeetingStatus::Completed,
            "{:?}",
            done.error_message
        );
        assert_eq!(
            done.drive_folder_url.as_deref(),
            Some("https://drive.google.com/drive/folders/F1")
        );
        let calls = drive.0.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let b = &calls[1];
        assert_eq!((b.account_id, b.meeting_id), (personal.id, meeting.id));
        assert_eq!(Some(b.folder_name.clone()), done.folder_name);
        assert!(b.summary_md.contains("Launch is Tuesday"));
        assert!(b.transcript_json.contains("receptionist"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A phone call two hours ago, and an unrelated meeting going on at upload time.
    struct PastCallCalendar;

    #[async_trait]
    impl CalendarProvider for PastCallCalendar {
        async fn list_events(
            &self,
            account: &ConnectedAccount,
            _start: chrono::DateTime<Utc>,
            _end: chrono::DateTime<Utc>,
        ) -> VxResult<Vec<CalendarEvent>> {
            let now = Utc::now();
            let ev = |id: &str, from, to| CalendarEvent {
                external_id: id.into(),
                account_id: account.id,
                profile: account.profile,
                title: id.into(),
                start_time: now + chrono::Duration::minutes(from),
                end_time: now + chrono::Duration::minutes(to),
                organizer_email: None,
                organizer_name: None,
                attendees: vec![],
                meeting_url: None,
                description: None,
            };
            Ok(vec![
                ev("phone-call", -125, -95),
                ev("at-upload-time", -5, 25),
            ])
        }
    }

    #[tokio::test]
    async fn a_phone_upload_is_matched_to_the_event_of_the_call_not_of_the_upload() {
        use crate::server::tests::{LOCAL, multipart, send, spawn_app};
        let (addr, state, root) = spawn_app().await;
        state.db.upsert_account(&personal_account()).unwrap();
        let ms =
            |minutes: i64| (Utc::now() + chrono::Duration::minutes(minutes)).timestamp_millis();
        let (call_start, call_end) = (ms(-120), ms(-100));
        let (ct, body) = multipart("Call with Bob.m4a", b"phone audio");
        let headers = format!(
            "{LOCAL}{ct}X-Recording-Start: {call_start}\r\nX-Recording-End: {call_end}\r\n"
        );
        let (status, text) = send(addr, "POST", "/api/upload", &headers, &body).await;
        assert_eq!(status, 200, "{text}");
        let id = state.db.list_meetings(1).unwrap()[0].id;
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert_eq!(m.started_at.timestamp_millis(), call_start);
        assert_eq!(m.ended_at.map(|t| t.timestamp_millis()), Some(call_end));
        assert_eq!(m.duration_ms, Some(20 * 60 * 1000));

        let pipeline = Pipeline {
            state: state.clone(),
            stt: Some(Arc::new(FakeStt)),
            llm: Some(Arc::new(FakeLlm)),
            calendar: Some(Arc::new(PastCallCalendar)),
            drive: None,
        };
        assert!(pipeline.run_next().await.unwrap()); // transcribe
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert_eq!(m.calendar_event_id.as_deref(), Some("phone-call"));

        // Garbage times fall back to the upload time instead of refusing the recording.
        let (ct, body) = multipart("Other.m4a", b"more audio");
        let headers = format!(
            "{LOCAL}{ct}X-Recording-Start: soon\r\nX-Recording-End: {}\r\n",
            ms(600)
        );
        let (status, text) = send(addr, "POST", "/api/upload", &headers, &body).await;
        assert_eq!(status, 200, "{text}");
        let _ = std::fs::remove_dir_all(root);
    }
}

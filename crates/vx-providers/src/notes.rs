use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use vx_core::{
    ActionItem, CalendarEvent, LlmMessage, LlmProvider, LlmRequest, LlmResponse, MeetingNotes,
    ProviderVendor, SpeakerMapping, Transcript, VxError, VxResult,
};

use crate::common;

const MAX_FOLDER_NAME_CHARS: usize = 180;

/// Smart meeting folder naming and structured Markdown generation.
pub struct MeetingNotesGenerator;

impl MeetingNotesGenerator {
    pub async fn generate(
        llm: &dyn LlmProvider,
        transcript: &Transcript,
        calendar_event: Option<&CalendarEvent>,
        model_override: Option<&str>,
    ) -> VxResult<MeetingNotes> {
        let model = model_override.filter(|m| !m.trim().is_empty());
        let request = notes_request(transcript, calendar_event, model);
        let response = llm.complete(request).await?;
        notes_from_response(response, transcript, calendar_event)
    }

    /// Deterministic readable `02_Transcript.md` output. The overload accepting notes
    /// applies only speaker names present in the validated generated mapping.
    pub fn render_transcript_markdown(transcript: &Transcript) -> String {
        render_transcript(transcript, &HashMap::new())
    }

    pub fn render_transcript_markdown_with_notes(
        transcript: &Transcript,
        notes: &MeetingNotes,
    ) -> String {
        let speakers = notes
            .speaker_map
            .iter()
            .map(|entry| (entry.raw_speaker_id.as_str(), entry.resolved_name.as_str()))
            .collect::<HashMap<_, _>>();
        render_transcript(transcript, &speakers)
    }
}

pub(crate) fn notes_request(
    transcript: &Transcript,
    calendar_event: Option<&CalendarEvent>,
    model_override: Option<&str>,
) -> LlmRequest {
    let system = r#"You create accurate, useful notes for Chris from a real meeting transcript. Ground every statement in the calendar context or transcript; never invent decisions, owners, dates, names, numbers, or follow-ups. Use readable names only when a voice can be confidently matched to a person named in the invite or transcript. Channel 0 is Chris. Unmatched speakers must retain a plain label such as Speaker 1. Produce a scannable, specific folder_name that explains the meeting topic at a glance (not a generic phrase), without the date prefix. Return exactly one JSON object with these required fields: title (string), executive_summary (string, a crisp TL;DR), folder_name (string, descriptive topic), key_decisions (array of strings), action_items (array of objects with owner, task, due where due is a string or null), key_facts_numbers (array of strings), open_questions_followups (array of strings), speaker_map (array of objects with raw_speaker_id, resolved_name, role_or_org string or null, confidence equal to high/medium/low). Return no prose outside JSON."#;
    let context = json!({
        "calendar_event": calendar_event.map(|event| json!({
            "title": event.title,
            "organizer": {"name":event.organizer_name, "email":event.organizer_email},
            "attendees": event.attendees.iter().map(|a| json!({"name":a.display_name,"email":a.email,"response_status":a.response_status})).collect::<Vec<_>>(),
            "description": event.description,
            "start_time": event.start_time,
            "end_time": event.end_time,
            "meeting_url": event.meeting_url,
        })),
        "meeting_date_time": calendar_event.map(|e| json!({"start":e.start_time,"end":e.end_time})).unwrap_or_else(|| json!({"transcript_created_at":transcript.created_at})),
        "transcript": {
            "provider": transcript.provider.as_str(),
            "model_id": transcript.model_id,
            "language": transcript.language,
            "duration_sec": transcript.duration_sec,
            // Segments carry every word; adding full_text would send the transcript twice.
            "segments": transcript.segments.iter().map(|s| json!({
                "start_sec":s.start_sec,
                "end_sec":s.end_sec,
                "channel":s.channel,
                "speaker_id":s.speaker_id,
                "speaker_name":s.speaker_name,
                "text":s.text,
                "confidence":s.confidence,
            })).collect::<Vec<_>>(),
        }
    });
    LlmRequest {
        model_id: model_override.map(str::to_owned),
        messages: vec![
            LlmMessage {
                role: "system".to_owned(),
                content: system.to_owned(),
            },
            LlmMessage {
                role: "user".to_owned(),
                content: format!(
                    "Create meeting notes from this context. Preserve uncertainty instead of guessing.\n{}",
                    context
                ),
            },
        ],
        temperature: Some(0.2),
        // Room for an hour-long meeting's JSON; a cut-off response fails the whole notes step.
        max_tokens: Some(8000),
        expect_json: true,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NotesPayload {
    title: String,
    executive_summary: String,
    folder_name: String,
    key_decisions: Vec<String>,
    action_items: Vec<PayloadActionItem>,
    key_facts_numbers: Vec<String>,
    open_questions_followups: Vec<String>,
    speaker_map: Vec<PayloadSpeaker>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadActionItem {
    owner: String,
    task: String,
    due: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadSpeaker {
    raw_speaker_id: String,
    // Models return null for speakers they cannot name; those entries are dropped below.
    resolved_name: Option<String>,
    role_or_org: Option<String>,
    confidence: Option<String>,
}

pub(crate) fn notes_from_response(
    response: LlmResponse,
    transcript: &Transcript,
    calendar_event: Option<&CalendarEvent>,
) -> VxResult<MeetingNotes> {
    let value = common::parse_json_content(&response.content)?;
    notes_from_value(
        value,
        response.provider,
        response.model_id,
        transcript,
        calendar_event,
    )
}

fn notes_from_value(
    value: Value,
    provider: ProviderVendor,
    model_id: String,
    transcript: &Transcript,
    calendar_event: Option<&CalendarEvent>,
) -> VxResult<MeetingNotes> {
    let payload: NotesPayload = serde_json::from_value(value).map_err(|_| VxError::Provider {
        provider: provider.as_str().to_owned(),
        detail: "meeting notes response did not match the required JSON schema".to_owned(),
    })?;
    let title = clean_required(payload.title, "meeting title", provider)?;
    let summary = clean_required(payload.executive_summary, "executive summary", provider)?;
    let topic = clean_required(payload.folder_name, "folder name", provider)?;
    let date_time = calendar_event
        .map(|event| event.start_time)
        .unwrap_or(transcript.created_at);
    let folder_name = safe_folder_name(&date_time, &topic);
    let key_decisions = clean_list(payload.key_decisions);
    let key_facts = clean_list(payload.key_facts_numbers);
    let open_questions = clean_list(payload.open_questions_followups);
    let action_items = payload
        .action_items
        .into_iter()
        .filter_map(|item| {
            let task = item.task.trim();
            if task.is_empty() {
                return None;
            }
            Some(ActionItem {
                owner: if item.owner.trim().is_empty() {
                    "Unassigned".to_owned()
                } else {
                    item.owner.trim().to_owned()
                },
                task: task.to_owned(),
                due: item
                    .due
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
            })
        })
        .collect::<Vec<_>>();
    let speaker_map = validate_speaker_map(payload.speaker_map, transcript, calendar_event);
    let markdown_body = render_summary(
        &title,
        &summary,
        &key_decisions,
        &action_items,
        &key_facts,
        &open_questions,
        calendar_event,
        transcript,
    );
    Ok(MeetingNotes {
        folder_name,
        title,
        executive_summary: summary,
        key_decisions,
        action_items,
        speaker_map,
        markdown_body,
        model_id,
        provider,
    })
}

fn clean_required(value: String, field: &str, provider: ProviderVendor) -> VxResult<String> {
    let value = value.trim().to_owned();
    if value.is_empty() {
        Err(VxError::Provider {
            provider: provider.as_str().to_owned(),
            detail: format!("meeting notes response is missing {field}"),
        })
    } else {
        Ok(value)
    }
}

fn clean_list(items: Vec<String>) -> Vec<String> {
    items
        .into_iter()
        .map(|item| item.trim().to_owned())
        .filter(|item| !item.is_empty())
        .collect()
}

/// Sanitize content from a model before it becomes a local folder or Google Drive name.
pub fn sanitize_folder_component(value: &str) -> String {
    let mut output = String::new();
    let mut previous_space = false;
    for ch in value.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            while output.ends_with(' ') {
                output.pop();
            }
            if !output.is_empty() && !output.ends_with('-') {
                output.push('-');
            }
            previous_space = false;
            continue;
        }
        if ch.is_whitespace() {
            if !previous_space && !output.is_empty() && !output.ends_with('-') {
                output.push(' ');
            }
            previous_space = true;
        } else {
            output.push(ch);
            previous_space = false;
        }
    }
    let trimmed = output
        .trim()
        .trim_matches(|c| matches!(c, '.' | '-' | ' '))
        .trim()
        .to_owned();
    let mut safe = trimmed
        .chars()
        .take(MAX_FOLDER_NAME_CHARS)
        .collect::<String>();
    while safe.ends_with(' ') || safe.ends_with('.') {
        safe.pop();
    }
    if safe.is_empty() || safe == "." || safe == ".." {
        "Meeting".to_owned()
    } else {
        safe
    }
}

fn safe_folder_name(date_time: &DateTime<Utc>, topic: &str) -> String {
    let date_prefix = date_time.format("%Y-%m-%d_%H-%M").to_string();
    let topic = sanitize_folder_component(topic);
    let without_prefix = topic
        .strip_prefix(&date_prefix)
        .map(|rest| {
            rest.trim_start_matches([' ', '—', '–', '-', '_'])
                .to_owned()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or(topic);
    let max_topic = MAX_FOLDER_NAME_CHARS.saturating_sub(date_prefix.chars().count() + 3);
    let topic = without_prefix.chars().take(max_topic).collect::<String>();
    format!("{date_prefix} — {}", sanitize_folder_component(&topic))
}

fn validate_speaker_map(
    generated: Vec<PayloadSpeaker>,
    transcript: &Transcript,
    calendar_event: Option<&CalendarEvent>,
) -> Vec<SpeakerMapping> {
    let participants = calendar_event
        .into_iter()
        .flat_map(|event| {
            event
                .attendees
                .iter()
                .filter_map(|a| a.display_name.as_deref())
                .chain(event.organizer_name.as_deref())
        })
        .map(normalize_person_name)
        .collect::<HashSet<_>>();
    let mut generated_by_raw = generated
        .into_iter()
        .filter(|item| {
            !item.raw_speaker_id.trim().is_empty()
                && item
                    .resolved_name
                    .as_deref()
                    .is_some_and(|n| !n.trim().is_empty())
        })
        .map(|item| (item.raw_speaker_id.clone(), item))
        .collect::<HashMap<_, _>>();
    let mut speaker_ids = transcript
        .segments
        .iter()
        .map(|segment| segment.speaker_id.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    speaker_ids.sort();
    speaker_ids.dedup();
    speaker_ids
        .into_iter()
        .map(|raw| {
            let fallback_name = transcript
                .segments
                .iter()
                .find(|s| s.speaker_id == raw)
                .and_then(|s| s.speaker_name.as_deref())
                .map(str::to_owned);
            if raw.eq_ignore_ascii_case("Channel 0") || raw.eq_ignore_ascii_case("Local") {
                return SpeakerMapping {
                    raw_speaker_id: raw,
                    resolved_name: "Chris".to_owned(),
                    role_or_org: Some("Local speaker".to_owned()),
                };
            }
            if let Some(name) = fallback_name.filter(|name| !name.trim().is_empty()) {
                return SpeakerMapping {
                    raw_speaker_id: raw,
                    resolved_name: name,
                    role_or_org: None,
                };
            }
            let Some(item) = generated_by_raw.remove(&raw) else {
                return SpeakerMapping {
                    raw_speaker_id: raw.clone(),
                    resolved_name: readable_speaker_label(&raw),
                    role_or_org: None,
                };
            };
            let name = item.resolved_name.as_deref().unwrap_or_default().trim();
            let confident_invitee = item
                .confidence
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("high"))
                && participants.contains(&normalize_person_name(name));
            let resolved_name = if confident_invitee {
                name.to_owned()
            } else {
                readable_speaker_label(&raw)
            };
            SpeakerMapping {
                raw_speaker_id: raw,
                resolved_name,
                role_or_org: if confident_invitee {
                    item.role_or_org
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                } else {
                    None
                },
            }
        })
        .collect()
}

fn readable_speaker_label(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower == "channel 0" || lower == "local" {
        "Chris".to_owned()
    } else if lower == "channel 1" {
        "Remote speaker".to_owned()
    } else {
        raw.trim().to_owned()
    }
}

fn normalize_person_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_summary(
    title: &str,
    summary: &str,
    decisions: &[String],
    actions: &[ActionItem],
    facts: &[String],
    open_questions: &[String],
    calendar_event: Option<&CalendarEvent>,
    transcript: &Transcript,
) -> String {
    let mut out = format!("# {title}\n\n## TL;DR\n\n{summary}\n\n## Key Decisions\n\n");
    render_bullets(&mut out, decisions, "No explicit decisions recorded.");
    out.push_str("\n## Action Items\n\n");
    if actions.is_empty() {
        out.push_str("No action items recorded.\n");
    } else {
        for item in actions {
            out.push_str(&format!("- **{}:** {}", item.owner, item.task));
            if let Some(due) = item.due.as_deref() {
                out.push_str(&format!(" _(Due: {due})_"));
            }
            out.push('\n');
        }
    }
    out.push_str("\n## Key Facts and Numbers\n\n");
    render_bullets(&mut out, facts, "No specific figures recorded.");
    out.push_str("\n## Open Questions and Follow-ups\n\n");
    render_bullets(&mut out, open_questions, "No open questions recorded.");
    out.push_str("\n## Meeting Metadata\n\n");
    if let Some(event) = calendar_event {
        out.push_str(&format!("- **Calendar event:** {}\n", event.title));
        out.push_str(&format!(
            "- **Time:** {} to {}\n",
            event.start_time.to_rfc3339(),
            event.end_time.to_rfc3339()
        ));
        if let Some(organizer) = event
            .organizer_name
            .as_deref()
            .or(event.organizer_email.as_deref())
        {
            out.push_str(&format!("- **Organizer:** {organizer}\n"));
        }
        let attendees = event
            .attendees
            .iter()
            .map(|a| a.display_name.as_deref().unwrap_or(&a.email))
            .filter(|name| !name.trim().is_empty())
            .collect::<Vec<_>>();
        if !attendees.is_empty() {
            out.push_str(&format!("- **Attendees:** {}\n", attendees.join(", ")));
        }
        if let Some(description) = event
            .description
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            out.push_str(&format!(
                "- **Invite description:** {}\n",
                description.trim()
            ));
        }
    } else {
        out.push_str(&format!(
            "- **Transcript date:** {}\n",
            transcript.created_at.to_rfc3339()
        ));
    }
    out.push_str(&format!(
        "- **Duration:** {:.1} minutes\n",
        transcript.duration_sec / 60.0
    ));
    out.push_str(&format!(
        "- **Transcript language:** {}\n",
        transcript.language.as_deref().unwrap_or("Not detected")
    ));
    out
}

fn render_bullets(out: &mut String, items: &[String], empty: &str) {
    if items.is_empty() {
        out.push_str(&format!("{empty}\n"));
    } else {
        for item in items {
            out.push_str(&format!("- {item}\n"));
        }
    }
}

fn render_transcript(transcript: &Transcript, speakers: &HashMap<&str, &str>) -> String {
    let mut out = String::from("# Transcript\n\n");
    for segment in &transcript.segments {
        let mapped = speakers.get(segment.speaker_id.as_str()).copied();
        let speaker = if segment.speaker_id.eq_ignore_ascii_case("Channel 0") {
            "Chris"
        } else {
            mapped
                .or(segment.speaker_name.as_deref())
                .unwrap_or_else(|| {
                    if segment.speaker_id.eq_ignore_ascii_case("Channel 1") {
                        "Remote speaker"
                    } else {
                        &segment.speaker_id
                    }
                })
        };
        let mins = (segment.start_sec.max(0.0) as u64) / 60;
        let secs = (segment.start_sec.max(0.0) as u64) % 60;
        out.push_str(&format!(
            "**[{mins:02}:{secs:02}] {speaker}:** {}\n\n",
            segment.text.trim()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use vx_core::TranscriptSegment;

    fn transcript() -> Transcript {
        Transcript {
            provider: ProviderVendor::Deepgram,
            model_id: "nova-3".into(),
            language: Some("en-US".into()),
            duration_sec: 125.0,
            segments: vec![
                TranscriptSegment {
                    index: 0,
                    start_sec: 0.0,
                    end_sec: 2.0,
                    channel: Some(0),
                    speaker_id: "Channel 0".into(),
                    speaker_name: None,
                    text: "Let's discuss the launch.".into(),
                    confidence: Some(0.95),
                },
                TranscriptSegment {
                    index: 1,
                    start_sec: 4.0,
                    end_sec: 8.0,
                    channel: Some(1),
                    speaker_id: "Speaker 1".into(),
                    speaker_name: None,
                    text: "We can launch on Friday.".into(),
                    confidence: Some(0.91),
                },
            ],
            full_text: "Let's discuss the launch. We can launch on Friday.".into(),
            created_at: Utc.with_ymd_and_hms(2026, 11, 24, 19, 30, 0).unwrap(),
        }
    }

    fn payload() -> Value {
        json!({
            "title":"Acme launch planning",
            "executive_summary":"The team aligned on a Friday launch after confirming the final setup steps.",
            "folder_name":"Acme Roofing — AI Receptionist Launch Plan",
            "key_decisions":["Target Friday for launch."],
            "action_items":[{"owner":"Sarah Lee","task":"Confirm the final setup","due":"Friday"}],
            "key_facts_numbers":["Launch target is Friday."],
            "open_questions_followups":["Confirm the exact launch time."],
            "speaker_map":[
                {"raw_speaker_id":"Channel 0","resolved_name":"Chris","role_or_org":"Host","confidence":"high"},
                {"raw_speaker_id":"Speaker 1","resolved_name":"Sarah Lee","role_or_org":"Account lead","confidence":"high"}
            ]
        })
    }

    #[test]
    fn notes_request_sends_the_transcript_once_with_room_for_long_meetings() {
        let request = notes_request(&transcript(), None, None);
        let user = &request.messages[1].content;
        assert_eq!(
            user.matches("We can launch on Friday.").count(),
            1,
            "transcript text must not be sent twice"
        );
        // Notes for an hour-long meeting overflow 3000 tokens and the JSON gets cut off.
        assert!(request.max_tokens.unwrap() >= 8000);
    }

    #[test]
    fn unnamed_speaker_with_null_name_is_accepted_and_keeps_plain_label() {
        // Real gpt-4.1-mini output for an unmatched voice: resolved_name and confidence null.
        let mut value = payload();
        value["speaker_map"] = json!([
            {"raw_speaker_id":"Speaker 1","resolved_name":null,"role_or_org":null,"confidence":null}
        ]);
        let notes = notes_from_value(
            value,
            ProviderVendor::OpenRouter,
            "model".into(),
            &transcript(),
            None,
        )
        .unwrap();
        let speaker = notes
            .speaker_map
            .iter()
            .find(|m| m.raw_speaker_id == "Speaker 1")
            .unwrap();
        assert_eq!(speaker.resolved_name, "Speaker 1");
    }

    #[test]
    fn sanitizes_folder_names_for_filesystems_and_drive() {
        assert_eq!(
            sanitize_folder_component("2026/11:24 * Acme?  "),
            "2026-11-24-Acme"
        );
        assert_eq!(sanitize_folder_component(".."), "Meeting");
        let notes = notes_from_value(
            payload(),
            ProviderVendor::OpenRouter,
            "model".into(),
            &transcript(),
            None,
        )
        .unwrap();
        assert_eq!(
            notes.folder_name,
            "2026-11-24_19-30 — Acme Roofing — AI Receptionist Launch Plan"
        );
        assert!(notes.folder_name.chars().count() <= 180);
    }

    #[test]
    fn renders_complete_scannable_summary_and_named_timestamped_transcript() {
        let mut cal = sample_event();
        cal.title = "Acme launch planning".into();
        let notes = notes_from_value(
            payload(),
            ProviderVendor::OpenRouter,
            "model".into(),
            &transcript(),
            Some(&cal),
        )
        .unwrap();
        for heading in [
            "## TL;DR",
            "## Key Decisions",
            "## Action Items",
            "## Key Facts and Numbers",
            "## Open Questions and Follow-ups",
            "## Meeting Metadata",
        ] {
            assert!(notes.markdown_body.contains(heading), "missing {heading}");
        }
        assert!(
            notes
                .markdown_body
                .contains("**Sarah Lee:** Confirm the final setup")
        );
        assert_eq!(
            notes
                .speaker_map
                .iter()
                .find(|s| s.raw_speaker_id == "Channel 0")
                .unwrap()
                .resolved_name,
            "Chris"
        );
        assert_eq!(
            notes
                .speaker_map
                .iter()
                .find(|s| s.raw_speaker_id == "Speaker 1")
                .unwrap()
                .resolved_name,
            "Sarah Lee"
        );
        let transcript_md =
            MeetingNotesGenerator::render_transcript_markdown_with_notes(&transcript(), &notes);
        assert!(transcript_md.contains("[00:00] Chris"));
        assert!(transcript_md.contains("[00:04] Sarah Lee"));
        assert!(!transcript_md.contains("Channel 0"));
    }

    #[test]
    fn refuses_bad_or_incomplete_model_json_without_fabricating_notes() {
        assert!(common::parse_json_content("Here are your notes: {\"title\":\"x\"}").is_err());
        assert!(
            notes_from_value(
                json!({"title":"x"}),
                ProviderVendor::OpenAi,
                "gpt".into(),
                &transcript(),
                None
            )
            .is_err()
        );
        let value = payload();
        let notes = notes_from_value(
            value,
            ProviderVendor::OpenAi,
            "gpt".into(),
            &transcript(),
            None,
        )
        .unwrap();
        assert_eq!(notes.provider, ProviderVendor::OpenAi);
    }

    #[test]
    fn request_carries_calendar_context_and_speaker_labeled_transcript_as_json() {
        let event = sample_event();
        let request = notes_request(&transcript(), Some(&event), Some("override-model"));
        assert!(request.expect_json);
        assert_eq!(request.model_id.as_deref(), Some("override-model"));
        assert!(request.messages[1].content.contains("Chris"));
        assert!(request.messages[1].content.contains("Speaker 1"));
        assert!(request.messages[1].content.contains("Acme planning"));
    }

    fn sample_event() -> CalendarEvent {
        serde_json::from_value(json!({
            "external_id": "event-1",
            "account_id": "00000000-0000-0000-0000-000000000000",
            "profile": "work_pme",
            "title": "Acme planning",
            "start_time": "2026-11-24T19:30:00Z",
            "end_time": "2026-11-24T20:00:00Z",
            "organizer_email": "chris@example.com",
            "organizer_name": "Chris",
            "attendees": [{
                "email": "sarah@example.com",
                "display_name": "Sarah Lee",
                "response_status": "accepted"
            }],
            "meeting_url": "https://meet.example/1",
            "description": "Discuss launch planning"
        }))
        .unwrap()
    }
}

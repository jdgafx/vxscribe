//! "Think out loud" write-ups: one person talking freely for minutes or hours, turned into a
//! title, a summary, key ideas by topic, decisions, to-dos, open questions and coding tasks.
//!
//! The instructions live in `prompts/think-out-loud.md` (built in; a copy in the config folder
//! overrides it, see `vx-app`), so they can be tuned without touching code. The model returns
//! JSON; this module renders it to Markdown, so the layout of `01_Summary_and_Notes.md` is fixed
//! whatever the prompt says.

use chrono::{DateTime, FixedOffset};
use serde::Deserialize;
use serde_json::Value;
use vx_core::{
    LlmMessage, LlmProvider, LlmRequest, ProviderVendor, Transcript, TranscriptSegment, VxError,
    VxResult,
};

use crate::common;
use crate::transcript_doc::{THINK_OUT_LOUD, human_duration};

/// The built-in write-up prompt (`crates/vx-providers/prompts/think-out-loud.md`).
pub const BUILTIN_PROMPT: &str = include_str!("../prompts/think-out-loud.md");

/// Transcript characters per request (~25k tokens, about two hours of talk). A longer session is
/// written up part by part, then the parts are merged into one write-up.
/// The heading `01_Summary_and_Notes.md` carries when the session was filed without a write-up.
pub const NO_WRITE_UP_HEADING: &str = "## No write-up";

pub const MAX_TRANSCRIPT_CHARS: usize = 100_000;
/// About 24 hours of talk. Past that the session is refused instead of billed open-endedly.
const MAX_PARTS: usize = 12;

/// What the write-up header says about the session.
pub struct ThinkContext<'a> {
    pub host_name: Option<&'a str>,
    pub started_at: DateTime<FixedOffset>,
    pub duration_sec: f64,
    /// Where it was recorded, e.g. "Think out loud (phone)".
    pub source: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct ThinkWriteup {
    pub title: String,
    /// Topic for the folder name (no date; the caller adds it).
    pub folder_topic: String,
    pub markdown: String,
    pub provider: ProviderVendor,
    pub model_id: String,
}

#[derive(Debug, Deserialize)]
struct Payload {
    title: String,
    #[serde(default)]
    folder_name: String,
    summary: String,
    #[serde(default)]
    topics: Vec<Topic>,
    #[serde(default)]
    decisions: Vec<String>,
    #[serde(default)]
    todos: Vec<String>,
    #[serde(default)]
    open_questions: Vec<String>,
    #[serde(default)]
    coding_tasks: Vec<CodingTask>,
    #[serde(default)]
    quotes: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Topic {
    topic: String,
    #[serde(default)]
    ideas: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CodingTask {
    task: String,
    #[serde(default)]
    project: Option<String>,
}

/// The prompt text without its leading `<!-- ... -->` note to the reader, `{host}` filled in.
pub fn prompt_text(raw: &str, host_name: Option<&str>) -> String {
    let mut body = raw.trim_start();
    if let Some(rest) = body.strip_prefix("<!--")
        && let Some(end) = rest.find("-->")
    {
        body = rest[end + 3..].trim_start();
    }
    body.trim_end()
        .replace("{host}", host(host_name).unwrap_or("the speaker"))
}

fn host(host_name: Option<&str>) -> Option<&str> {
    host_name.map(str::trim).filter(|n| !n.is_empty())
}

fn stamp(sec: f64) -> String {
    let total = sec.max(0.0) as u64;
    if total >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            total / 3600,
            (total / 60) % 60,
            total % 60
        )
    } else {
        format!("{:02}:{:02}", total / 60, total % 60)
    }
}

/// The transcript as timestamped lines, one per segment (one speaker, so no names).
fn transcript_lines(segments: &[TranscriptSegment]) -> Vec<String> {
    let mut sorted: Vec<&TranscriptSegment> = segments.iter().collect();
    sorted.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    sorted
        .into_iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| format!("[{}] {}", stamp(s.start_sec), s.text.trim()))
        .collect()
}

/// Consecutive runs of lines whose total length stays under `budget` each (a single longer
/// line is cut at word boundaries).
fn split_lines(lines: Vec<String>, budget: usize) -> Vec<String> {
    let budget = budget.max(200);
    let mut parts = Vec::new();
    let mut current = String::new();
    let push = |piece: &str, current: &mut String, parts: &mut Vec<String>| {
        if !current.is_empty() && current.len() + piece.len() + 1 > budget {
            parts.push(std::mem::take(current));
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(piece);
    };
    for line in lines {
        if line.len() < budget {
            push(&line, &mut current, &mut parts);
            continue;
        }
        let mut chunk = String::new();
        for word in line.split_whitespace() {
            if !chunk.is_empty() && chunk.len() + word.len() + 1 >= budget {
                push(&chunk, &mut current, &mut parts);
                chunk.clear();
            }
            if !chunk.is_empty() {
                chunk.push(' ');
            }
            chunk.push_str(word);
        }
        if !chunk.is_empty() {
            push(&chunk, &mut current, &mut parts);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

fn request(system: &str, user: String, model: Option<&str>) -> LlmRequest {
    LlmRequest {
        model_id: model.map(str::to_owned),
        messages: vec![
            LlmMessage {
                role: "system".to_owned(),
                content: system.to_owned(),
            },
            LlmMessage {
                role: "user".to_owned(),
                content: user,
            },
        ],
        temperature: Some(0.2),
        max_tokens: Some(8000),
        expect_json: true,
    }
}

fn parse(content: &str, provider: ProviderVendor) -> VxResult<(Payload, Value)> {
    let value = common::parse_json_content(content)?;
    let payload: Payload =
        serde_json::from_value(value.clone()).map_err(|_| VxError::Provider {
            provider: provider.as_str().to_owned(),
            detail: "think-out-loud write-up did not match the required JSON fields".to_owned(),
        })?;
    if payload.title.trim().is_empty() || payload.summary.trim().is_empty() {
        return Err(VxError::Provider {
            provider: provider.as_str().to_owned(),
            detail: "think-out-loud write-up is missing its title or summary".to_owned(),
        });
    }
    Ok((payload, value))
}

/// Write up a think-out-loud transcript with `prompt` (the raw prompt file).
pub async fn generate(
    llm: &dyn LlmProvider,
    transcript: &Transcript,
    prompt: &str,
    ctx: &ThinkContext<'_>,
) -> VxResult<ThinkWriteup> {
    generate_with_budget(llm, transcript, prompt, ctx, MAX_TRANSCRIPT_CHARS).await
}

pub async fn generate_with_budget(
    llm: &dyn LlmProvider,
    transcript: &Transcript,
    prompt: &str,
    ctx: &ThinkContext<'_>,
    budget: usize,
) -> VxResult<ThinkWriteup> {
    let system = prompt_text(prompt, ctx.host_name);
    let parts = split_lines(transcript_lines(&transcript.segments), budget);
    if parts.is_empty() {
        return Err(VxError::Refused(crate::stt::NO_SPEECH.into()));
    }
    if parts.len() > MAX_PARTS {
        return Err(VxError::InvalidInput(format!(
            "the recording is too long for one write-up ({} parts; at most {MAX_PARTS})",
            parts.len()
        )));
    }
    let intro = format!(
        "Transcript of the session (recorded {}, {} long). Timestamps are from the start.",
        ctx.started_at.format("%Y-%m-%d %H:%M"),
        human_duration(ctx.duration_sec)
    );
    let response = if parts.len() == 1 {
        llm.complete(request(&system, format!("{intro}\n\n{}", parts[0]), None))
            .await?
    } else {
        let mut partials = Vec::with_capacity(parts.len());
        for (i, part) in parts.iter().enumerate() {
            let response = llm
                .complete(request(
                    &system,
                    format!(
                        "{intro}\nThis is part {} of {} of one long session, in order. Write up this part only, with the same JSON fields.\n\n{part}",
                        i + 1,
                        parts.len()
                    ),
                    None,
                ))
                .await?;
            partials.push(parse(&response.content, response.provider)?.1);
        }
        llm.complete(request(
            &system,
            format!(
                "{intro}\nThese are write-ups of the consecutive parts of one long session, in order. Merge them into ONE write-up of the whole session with the same JSON fields: one title, one summary and one folder_name for the whole session; group ideas by topic across parts; keep every distinct idea, decision, to-do, open question and coding task once (merge repeats, keep the later position where the speaker changed their mind); add nothing that is not in the parts.\n\n{}",
                Value::Array(partials)
            ),
            None,
        ))
        .await?
    };
    let (payload, _) = parse(&response.content, response.provider)?;
    let title = one_line(&payload.title);
    let folder_topic = Some(one_line(&payload.folder_name))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| title.clone());
    let markdown = render(&payload, ctx, response.provider, &response.model_id);
    Ok(ThinkWriteup {
        title,
        folder_topic,
        markdown,
        provider: response.provider,
        model_id: response.model_id,
    })
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|s| one_line(s))
        .filter(|s| !s.is_empty())
        .collect()
}

fn header(out: &mut String, title: &str, ctx: &ThinkContext<'_>) {
    out.push_str(&format!("# {}\n\n", one_line(title)));
    let mut meta = vec![
        format!("**Type:** {THINK_OUT_LOUD}"),
        format!("**Recorded:** {}", ctx.started_at.format("%Y-%m-%d %H:%M")),
        format!("**Length:** {}", human_duration(ctx.duration_sec)),
    ];
    if let Some(source) = ctx.source {
        meta.push(format!("**Source:** {source}"));
    }
    out.push_str(&meta.join("  \n"));
    out.push_str("\n\n");
}

fn bullets(out: &mut String, heading: &str, items: &[String], prefix: &str) {
    out.push_str(&format!("## {heading}\n\n"));
    let items = clean(items);
    if items.is_empty() {
        out.push_str("_None mentioned._\n\n");
        return;
    }
    for item in items {
        out.push_str(&format!("{prefix}{item}\n"));
    }
    out.push('\n');
}

fn render(p: &Payload, ctx: &ThinkContext<'_>, provider: ProviderVendor, model: &str) -> String {
    let mut out = String::new();
    header(&mut out, &p.title, ctx);
    out.push_str(&format!("## Summary\n\n{}\n\n", p.summary.trim()));
    out.push_str("## Key ideas\n\n");
    let topics: Vec<(String, Vec<String>)> = p
        .topics
        .iter()
        .map(|t| (one_line(&t.topic), clean(&t.ideas)))
        .filter(|(topic, ideas)| !topic.is_empty() || !ideas.is_empty())
        .collect();
    if topics.is_empty() {
        out.push_str("_None mentioned._\n\n");
    }
    for (topic, ideas) in topics {
        out.push_str(&format!(
            "### {}\n\n",
            if topic.is_empty() { "Other" } else { &topic }
        ));
        for idea in ideas {
            out.push_str(&format!("- {idea}\n"));
        }
        out.push('\n');
    }
    bullets(&mut out, "Decisions", &p.decisions, "- ");
    bullets(&mut out, "To-dos", &p.todos, "- [ ] ");
    bullets(&mut out, "Open questions", &p.open_questions, "- ");
    out.push_str("## Coding tasks\n\n");
    let tasks: Vec<_> = p
        .coding_tasks
        .iter()
        .map(|t| {
            (
                one_line(&t.task),
                t.project.as_deref().map(one_line).filter(|p| !p.is_empty()),
            )
        })
        .filter(|(task, _)| !task.is_empty())
        .collect();
    if tasks.is_empty() {
        out.push_str("_None mentioned._\n\n");
    }
    for (task, project) in &tasks {
        match project {
            Some(project) => out.push_str(&format!("- [ ] **{project}:** {task}\n")),
            None => out.push_str(&format!("- [ ] {task} _(no project named)_\n")),
        }
    }
    if !tasks.is_empty() {
        out.push('\n');
    }
    let quotes = clean(&p.quotes);
    if !quotes.is_empty() {
        out.push_str("## In your words\n\n");
        for q in quotes {
            out.push_str(&format!("> \"{}\"\n\n", q.trim_matches('"')));
        }
    }
    out.push_str(&format!(
        "---\n_Written up by {} ({model}) from the transcript in 02_Transcript.md._\n",
        provider.as_str()
    ));
    out
}

/// `01_Summary_and_Notes.md` when no write-up could be made (no LLM configured): the header,
/// why, and how to get one. The transcript is saved next to it as usual.
pub fn transcript_only(title: &str, ctx: &ThinkContext<'_>, why: &str) -> String {
    let mut out = String::new();
    header(&mut out, title, ctx);
    out.push_str(&format!(
        "{NO_WRITE_UP_HEADING}\n\n{}\n\nThe full transcript is in 02_Transcript.md. To get the organized \
         write-up, set a notes model in VX Scribe Settings › Providers (an API key, or the local \
         claude/codex command), then press Retry on this recording.\n",
        why.trim()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::{TimeZone, Utc};
    use std::sync::Mutex;
    use vx_core::{CalendarEvent, LlmResponse, MeetingNotes};

    struct Scripted {
        replies: Mutex<Vec<String>>,
        seen: Mutex<Vec<LlmRequest>>,
    }

    #[async_trait]
    impl LlmProvider for Scripted {
        fn vendor(&self) -> ProviderVendor {
            ProviderVendor::OpenRouter
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        async fn complete(&self, request: LlmRequest) -> VxResult<LlmResponse> {
            self.seen.lock().unwrap().push(request);
            let content = self.replies.lock().unwrap().remove(0);
            Ok(LlmResponse {
                provider: ProviderVendor::OpenRouter,
                model_id: "test-model".into(),
                content,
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
            unreachable!()
        }
    }

    fn transcript(lines: &[(f64, &str)]) -> Transcript {
        Transcript {
            provider: ProviderVendor::Deepgram,
            model_id: "nova-3".into(),
            language: Some("en".into()),
            duration_sec: 180.0,
            segments: lines
                .iter()
                .enumerate()
                .map(|(index, (start, text))| TranscriptSegment {
                    index,
                    start_sec: *start,
                    end_sec: start + 5.0,
                    channel: None,
                    speaker_id: "Speaker 0".into(),
                    speaker_name: None,
                    text: (*text).into(),
                    confidence: None,
                })
                .collect(),
            full_text: lines.iter().map(|l| l.1).collect::<Vec<_>>().join(" "),
            created_at: Utc.with_ymd_and_hms(2026, 11, 28, 15, 0, 0).unwrap(),
        }
    }

    fn ctx() -> ThinkContext<'static> {
        ThinkContext {
            host_name: Some("Chris"),
            started_at: Utc
                .with_ymd_and_hms(2026, 11, 28, 15, 0, 0)
                .unwrap()
                .fixed_offset(),
            duration_sec: 180.0,
            source: Some("Think out loud (phone)"),
        }
    }

    const REPLY: &str = r#"{"title":"Planning the VX Scribe phone app","folder_name":"VX Scribe phone app plan",
      "summary":"Chris worked out how to record on his phone.","topics":[{"topic":"Phone","ideas":["Record offline","Sync later"]}],
      "decisions":["Use the daemon web UI as a PWA"],"todos":["Call the dentist"],"open_questions":["Does screen-off recording survive?"],
      "coding_tasks":[{"task":"Add a share target","project":"vxscribe"},{"task":"Write a backup script","project":null}],
      "quotes":["coding from anywhere"]}"#;

    #[test]
    fn prompt_file_strips_its_note_and_names_the_host() {
        let text = prompt_text(BUILTIN_PROMPT, Some("Chris"));
        assert!(!text.contains("<!--"));
        assert!(text.starts_with("You turn a recording of Chris"));
        assert!(!text.contains("{host}"));
        for field in [
            "title",
            "folder_name",
            "summary",
            "topics",
            "decisions",
            "todos",
            "open_questions",
            "coding_tasks",
            "quotes",
        ] {
            assert!(text.contains(&format!("- {field} (")), "{field}");
        }
    }

    #[tokio::test]
    async fn renders_every_section_from_the_json() {
        let llm = Scripted {
            replies: Mutex::new(vec![REPLY.into()]),
            seen: Mutex::new(Vec::new()),
        };
        let t = transcript(&[(0.0, "so I was thinking"), (65.0, "coding from anywhere")]);
        let w = generate(&llm, &t, BUILTIN_PROMPT, &ctx()).await.unwrap();
        assert_eq!(w.title, "Planning the VX Scribe phone app");
        assert_eq!(w.folder_topic, "VX Scribe phone app plan");
        let md = &w.markdown;
        for want in [
            "# Planning the VX Scribe phone app",
            "**Type:** Think out loud",
            "**Source:** Think out loud (phone)",
            "## Summary",
            "### Phone\n\n- Record offline\n- Sync later",
            "## Decisions\n\n- Use the daemon web UI as a PWA",
            "## To-dos\n\n- [ ] Call the dentist",
            "## Open questions\n\n- Does screen-off recording survive?",
            "- [ ] **vxscribe:** Add a share target",
            "- [ ] Write a backup script _(no project named)_",
            "> \"coding from anywhere\"",
        ] {
            assert!(md.contains(want), "missing {want:?} in\n{md}");
        }
        let seen = llm.seen.lock().unwrap();
        assert!(
            seen[0].messages[0]
                .content
                .contains("Chris thinking out loud")
        );
        assert!(
            seen[0].messages[1]
                .content
                .contains("[01:05] coding from anywhere")
        );
    }

    #[tokio::test]
    async fn a_long_session_is_written_up_in_parts_then_merged() {
        let llm = Scripted {
            replies: Mutex::new(vec![REPLY.into(), REPLY.into(), REPLY.into(), REPLY.into()]),
            seen: Mutex::new(Vec::new()),
        };
        let line = "word ".repeat(60);
        let t = transcript(&[(0.0, &line), (10.0, &line), (20.0, &line)]);
        let w = generate_with_budget(&llm, &t, BUILTIN_PROMPT, &ctx(), 400)
            .await
            .unwrap();
        assert!(w.markdown.contains("## Coding tasks"));
        let seen = llm.seen.lock().unwrap();
        assert_eq!(seen.len(), 4, "three parts and one merge");
        assert!(seen[0].messages[1].content.contains("part 1 of 3"));
        assert!(
            seen[3].messages[1]
                .content
                .contains("Merge them into ONE write-up")
        );
        assert!(
            !seen[3].messages[1].content.contains(&line),
            "merge sends no transcript"
        );
    }

    #[tokio::test]
    async fn empty_lists_read_none_mentioned_and_bad_json_fails() {
        let llm = Scripted {
            replies: Mutex::new(vec![
                r#"{"title":"Short","summary":"Little was said."}"#.into(),
                r#"{"summary":"no title"}"#.into(),
            ]),
            seen: Mutex::new(Vec::new()),
        };
        let t = transcript(&[(0.0, "hmm")]);
        let w = generate(&llm, &t, BUILTIN_PROMPT, &ctx()).await.unwrap();
        assert_eq!(w.markdown.matches("_None mentioned._").count(), 5);
        assert!(generate(&llm, &t, BUILTIN_PROMPT, &ctx()).await.is_err());
    }

    #[test]
    fn transcript_only_says_why() {
        let md = transcript_only("Think out loud", &ctx(), "No notes model is configured.");
        assert!(md.contains("**Type:** Think out loud"));
        assert!(md.contains("## No write-up\n\nNo notes model is configured."));
        assert!(md.contains("02_Transcript.md"));
    }
}

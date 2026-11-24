use vx_core::{CalendarEvent, LlmProvider, MeetingNotes, Transcript, VxError, VxResult};

/// Smart creative meeting folder namer, speaker attribution mapper, and structured
/// Markdown notes generator (`01_Summary_and_Notes.md` + `02_Transcript.md`).
pub struct MeetingNotesGenerator;

impl MeetingNotesGenerator {
    pub async fn generate(
        _llm: &dyn LlmProvider,
        _transcript: &Transcript,
        _calendar_event: Option<&CalendarEvent>,
        _model_override: Option<&str>,
    ) -> VxResult<MeetingNotes> {
        Err(VxError::NotImplemented {
            subsystem: "vx-providers",
            feature: "MeetingNotesGenerator::generate (Worker 2)",
        })
    }

    /// Render a deterministic human-readable Markdown transcript (`02_Transcript.md`).
    pub fn render_transcript_markdown(transcript: &Transcript) -> String {
        let mut out = String::from("# Transcript\n\n");
        for seg in &transcript.segments {
            let speaker = seg.speaker_name.as_deref().unwrap_or(&seg.speaker_id);
            let mins = (seg.start_sec as u64) / 60;
            let secs = (seg.start_sec as u64) % 60;
            out.push_str(&format!(
                "**[{mins:02}:{secs:02}] {speaker}:** {}\n\n",
                seg.text.trim()
            ));
        }
        out
    }
}

//! The readable transcript a person gets: a header (title, date, duration, participants), then
//! paragraphs, each with a speaker name and a timestamp. One renderer for every place a
//! transcript is shown or exported: `02_Transcript.md` (local folder and Google Drive), the
//! meeting export (`.md` / `.txt`) and the extension's download.
//!
//! Speaker names: the microphone channel (`Channel 0`) is the person recording, by the name set
//! in Settings (`host_name`), else "Me". Voices on the meeting channel (`Channel 1 Speaker n`)
//! //! are "Remote 1", "Remote 2", ... unless the notes step matched one to an invitee. Single-channel
//! recordings have "Speaker 1", "Speaker 2", ..., counted from 1 whatever number or letter the
//! provider used (see `speaker_names`). The raw ids in the transcript are never changed.

use std::collections::HashMap;

use chrono::{DateTime, FixedOffset};
use vx_core::{Transcript, TranscriptSegment};

/// Name used for the microphone channel when no name is set in Settings.
pub const DEFAULT_HOST_NAME: &str = "Me";
/// Consecutive segments by one speaker less than this far apart read as one paragraph.
pub const MERGE_GAP_SEC: f64 = 2.0;
/// A paragraph that reaches this many words ends at the next segment boundary.
pub const MAX_PARAGRAPH_WORDS: usize = 120;

/// What the header says, and how speakers are named.
pub struct DocHeader<'a> {
    pub title: &'a str,
    /// When recording started, in the reader's time zone.
    pub started_at: DateTime<FixedOffset>,
    pub duration_sec: f64,
    /// Where the audio came from, e.g. "Browser meeting (microphone + meeting tab)".
    pub source: Option<&'a str>,
    /// The person recording (the microphone channel); `None` or blank reads as "Me".
    pub host_name: Option<&'a str>,
    /// Raw speaker id -> name, from the notes step's validated speaker map.
    pub names: &'a HashMap<String, String>,
    /// People on the calendar invite, when the meeting matched one.
    pub invited: &'a [String],
}

#[derive(Debug, Clone, PartialEq)]
pub struct Paragraph {
    pub speaker: String,
    pub start: f64,
    pub end: f64,
    pub text: String,
}

fn host(host_name: Option<&str>) -> &str {
    host_name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or(DEFAULT_HOST_NAME)
}

/// Placeholder names the notes step uses for speakers it could not identify.
fn is_placeholder(name: &str, raw: &str) -> bool {
    let n = name.trim();
    n.is_empty()
        || n.eq_ignore_ascii_case(raw.trim())
        || n.eq_ignore_ascii_case("Host")
        || n.eq_ignore_ascii_case("Remote speaker")
}

/// The name a reader sees for one segment's speaker.
pub fn speaker_name(
    segment: &TranscriptSegment,
    host_name: Option<&str>,
    names: &HashMap<String, String>,
) -> String {
    let id = segment.speaker_id.trim();
    if id.eq_ignore_ascii_case("Channel 0") || id.eq_ignore_ascii_case("Local") {
        return host(host_name).to_owned();
    }
    if let Some(name) = names.get(id).filter(|n| !is_placeholder(n, id)) {
        return name.trim().to_owned();
    }
    if let Some(name) = segment
        .speaker_name
        .as_deref()
        .filter(|n| !is_placeholder(n, id))
    {
        return name.trim().to_owned();
    }
    let number = |rest: &str| rest.trim().parse::<u32>().ok().map(|n| n + 1);
    if let Some(n) = id.strip_prefix("Channel 1 Speaker").and_then(number) {
        return format!("Remote {n}");
    }
    if id.eq_ignore_ascii_case("Channel 1") {
        return "Remote".to_owned();
    }
    if let Some(n) = id.strip_prefix("Speaker").and_then(number) {
        return format!("Speaker {n}");
    }
    id.to_owned()
}

/// A diarized speaker id read as (meeting channel?, number or letter): "Speaker 0", "Speaker 1",
/// "speaker_1", "spk_2", "Speaker A", "Channel 1 Speaker 0". Other ids (real names) give `None`.
fn speaker_slot(id: &str) -> Option<(bool, Result<u32, String>)> {
    let lower = id.trim().to_ascii_lowercase();
    let (remote, rest) = match lower.strip_prefix("channel 1 speaker") {
        Some(rest) => (true, rest),
        None => (
            false,
            lower
                .strip_prefix("speaker")
                .or_else(|| lower.strip_prefix("spk"))?,
        ),
    };
    let rest = rest.trim_start_matches([' ', '_', '-']);
    if let Ok(n) = rest.parse::<u32>() {
        return Some((remote, Ok(n)));
    }
    (!rest.is_empty() && rest.len() <= 3 && rest.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| (remote, Err(rest.to_owned())))
}

/// Raw speaker id -> the name a reader sees, for a whole transcript, so the transcript, the
/// meeting page and the notes all say the same thing. Numbered speakers count from 1 whatever
/// number the provider starts at (Deepgram 0, Gemini 1); lettered ones ("Speaker A") follow in
/// order of first appearance. Meeting-channel voices are "Remote n", the others "Speaker n".
pub fn speaker_names(
    transcript: &Transcript,
    host_name: Option<&str>,
    names: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut segments: Vec<&TranscriptSegment> = transcript.segments.iter().collect();
    segments.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    // Lowest number and highest label per family (false: Speaker n, true: Remote n).
    let mut lowest: HashMap<bool, u32> = HashMap::new();
    for segment in &segments {
        if let Some((remote, Ok(n))) = speaker_slot(&segment.speaker_id) {
            let low = lowest.entry(remote).or_insert(n);
            *low = (*low).min(n);
        }
    }
    let mut highest: HashMap<bool, u32> = HashMap::new();
    for segment in &segments {
        if let Some((remote, Ok(n))) = speaker_slot(&segment.speaker_id) {
            let label = n - lowest[&remote] + 1;
            let high = highest.entry(remote).or_insert(label);
            *high = (*high).max(label);
        }
    }
    let mut lettered: HashMap<(bool, String), u32> = HashMap::new();
    let mut out = HashMap::new();
    for segment in segments {
        let id = segment.speaker_id.trim();
        if out.contains_key(&segment.speaker_id) {
            continue;
        }
        let label = if id.eq_ignore_ascii_case("Channel 0") || id.eq_ignore_ascii_case("Local") {
            host(host_name).to_owned()
        } else if let Some(name) = names.get(id).filter(|n| !is_placeholder(n, id)) {
            name.trim().to_owned()
        } else if let Some(name) = segment
            .speaker_name
            .as_deref()
            .filter(|n| !is_placeholder(n, id))
        {
            name.trim().to_owned()
        } else if id.eq_ignore_ascii_case("Channel 1") {
            "Remote".to_owned()
        } else if let Some((remote, slot)) = speaker_slot(id) {
            let n = match slot {
                Ok(n) => n - lowest[&remote] + 1,
                Err(letter) => {
                    let next = lettered.len() as u32;
                    *lettered
                        .entry((remote, letter))
                        .or_insert_with(|| highest.get(&remote).copied().unwrap_or(0) + next + 1)
                }
            };
            format!("{} {n}", if remote { "Remote" } else { "Speaker" })
        } else {
            id.to_owned()
        };
        out.insert(segment.speaker_id.clone(), label);
    }
    out
}

/// The transcript as paragraphs, in time order.
pub fn paragraphs(
    transcript: &Transcript,
    host_name: Option<&str>,
    names: &HashMap<String, String>,
) -> Vec<Paragraph> {
    let labels = speaker_names(transcript, host_name, names);
    let mut segments: Vec<&TranscriptSegment> = transcript.segments.iter().collect();
    segments.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    let mut out: Vec<Paragraph> = Vec::new();
    for segment in segments {
        let text = segment.text.trim();
        if text.is_empty() {
            continue;
        }
        let speaker = labels
            .get(&segment.speaker_id)
            .cloned()
            .unwrap_or_else(|| speaker_name(segment, host_name, names));
        match out.last_mut() {
            Some(last)
                if last.speaker == speaker
                    && segment.start_sec - last.end <= MERGE_GAP_SEC
                    && last.text.split_whitespace().count() < MAX_PARAGRAPH_WORDS =>
            {
                last.end = last.end.max(segment.end_sec);
                last.text.push(' ');
                last.text.push_str(text);
            }
            _ => out.push(Paragraph {
                speaker,
                start: segment.start_sec,
                end: segment.end_sec,
                text: text.to_owned(),
            }),
        }
    }
    out
}

fn stamp(sec: f64, with_hours: bool) -> String {
    let total = sec.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total / 60) % 60, total % 60);
    if with_hours {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// "45 s", "12 min 05 s", "1 h 02 min".
pub fn human_duration(sec: f64) -> String {
    let total = sec.max(0.0).round() as u64;
    let (h, m, s) = (total / 3600, (total / 60) % 60, total % 60);
    if h > 0 {
        format!("{h} h {m:02} min")
    } else if m > 0 {
        format!("{m} min {s:02} s")
    } else {
        format!("{s} s")
    }
}

fn one_line(text: &str) -> String {
    let t: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn title_of(header: &DocHeader<'_>) -> String {
    let t = one_line(header.title);
    if t.is_empty() {
        "Untitled recording".to_owned()
    } else {
        t
    }
}

/// Everyone who speaks, in order of first words; the host first when they speak at all.
pub fn participants(paras: &[Paragraph], host_name: Option<&str>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for p in paras {
        if !seen.contains(&p.speaker) {
            seen.push(p.speaker.clone());
        }
    }
    let me = host(host_name);
    if let Some(i) = seen.iter().position(|s| s == me) {
        let first = seen.remove(i);
        seen.insert(0, first);
    }
    seen
}

struct Prepared {
    title: String,
    date: String,
    duration: String,
    participants: Vec<String>,
    invited: Vec<String>,
    source: Option<String>,
    hours: bool,
    paras: Vec<Paragraph>,
}

fn prepare(transcript: &Transcript, header: &DocHeader<'_>) -> Prepared {
    let paras = paragraphs(transcript, header.host_name, header.names);
    let duration = if header.duration_sec > 0.0 {
        header.duration_sec
    } else {
        transcript.duration_sec
    };
    let last = paras.iter().map(|p| p.start).fold(0.0, f64::max);
    Prepared {
        title: title_of(header),
        date: header
            .started_at
            .format("%A, %-d %B %Y, %H:%M (UTC%:z)")
            .to_string(),
        duration: human_duration(duration),
        participants: participants(&paras, header.host_name),
        invited: header
            .invited
            .iter()
            .map(|n| one_line(n))
            .filter(|n| !n.is_empty())
            .collect(),
        source: header.source.map(one_line).filter(|s| !s.is_empty()),
        hours: duration.max(last) >= 3600.0,
        paras,
    }
}

/// Markdown: `# Title`, a details list, `## Transcript`, then `**[mm:ss] Name:** text` paragraphs.
pub fn render_markdown(transcript: &Transcript, header: &DocHeader<'_>) -> String {
    let p = prepare(transcript, header);
    let esc = |s: &str| s.replace('#', "\\#");
    let mut out = format!(
        "# {}\n\n- **Date:** {}\n- **Duration:** {}\n",
        esc(&p.title),
        p.date,
        p.duration
    );
    if !p.participants.is_empty() {
        out.push_str(&format!(
            "- **Participants:** {}\n",
            p.participants.join(", ")
        ));
    }
    if !p.invited.is_empty() {
        out.push_str(&format!("- **Invited:** {}\n", p.invited.join(", ")));
    }
    if let Some(source) = &p.source {
        out.push_str(&format!("- **Source:** {source}\n"));
    }
    out.push_str("\n## Transcript\n\n");
    if p.paras.is_empty() {
        out.push_str("_No speech was heard._\n");
    }
    for para in &p.paras {
        out.push_str(&format!(
            "**[{}] {}:** {}\n\n",
            stamp(para.start, p.hours),
            para.speaker,
            para.text
        ));
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

/// Plain text: the title, `Key: value` header lines, a blank line, then `[mm:ss] Name: text`.
pub fn render_text(transcript: &Transcript, header: &DocHeader<'_>) -> String {
    let p = prepare(transcript, header);
    let mut out = format!(
        "{}\n{}\nDate: {}\nDuration: {}\n",
        p.title,
        "=".repeat(p.title.chars().count().min(80)),
        p.date,
        p.duration
    );
    if !p.participants.is_empty() {
        out.push_str(&format!("Participants: {}\n", p.participants.join(", ")));
    }
    if !p.invited.is_empty() {
        out.push_str(&format!("Invited: {}\n", p.invited.join(", ")));
    }
    if let Some(source) = &p.source {
        out.push_str(&format!("Source: {source}\n"));
    }
    out.push('\n');
    if p.paras.is_empty() {
        out.push_str("(No speech was heard.)\n");
    }
    for para in &p.paras {
        out.push_str(&format!(
            "[{}] {}: {}\n\n",
            stamp(para.start, p.hours),
            para.speaker,
            para.text
        ));
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

/// `source` of a think-out-loud session recorded in the Chrome extension.
pub const SOURCE_EXTENSION_THINK: &str = "chrome-extension:think";
/// `source` of a think-out-loud session recorded by the daemon (tray or web UI, microphone only).
pub const SOURCE_DESKTOP_THINK: &str = "desktop:think";
/// `source` prefix of a think-out-loud recording uploaded from a phone or imported
/// (`think:<platform>:<device>`, or `think:upload`).
pub const SOURCE_THINK_PREFIX: &str = "think:";
/// The type name a think-out-loud session is filed under.
pub const THINK_OUT_LOUD: &str = "Think out loud";

/// Whether a meeting's `source` is a think-out-loud session (any device).
pub fn is_think_out_loud(source: &str) -> bool {
    source == SOURCE_EXTENSION_THINK
        || source == SOURCE_DESKTOP_THINK
        || source.starts_with(SOURCE_THINK_PREFIX)
}

/// How a meeting's `source` field reads in a transcript header.
pub fn source_label(source: &str) -> Option<&'static str> {
    Some(match source {
        SOURCE_EXTENSION_THINK => "Think out loud (browser microphone)",
        SOURCE_DESKTOP_THINK => "Think out loud (this computer's microphone)",
        "think:upload" => "Think out loud (uploaded recording)",
        s if s.starts_with(SOURCE_THINK_PREFIX) => "Think out loud (phone)",
        "chrome-extension:meeting" => "Browser meeting (your microphone + the meeting tab)",
        "chrome-extension:dictation" => "Dictation (microphone)",
        "desktop" => "Desktop recording (your microphone + this computer's audio)",
        "upload" => "Uploaded recording",
        s if s.starts_with("android") || s.starts_with("phone:") => "Phone recording",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Transcript {
        Transcript {
            segments: list
                .iter()
                .enumerate()
                .map(|(i, id)| TranscriptSegment {
                    index: i,
                    start_sec: i as f64,
                    end_sec: i as f64 + 0.5,
                    channel: None,
                    speaker_id: (*id).to_owned(),
                    speaker_name: None,
                    text: "words".into(),
                    confidence: None,
                })
                .collect(),
            ..meeting()
        }
    }

    /// Every provider's ids read the same way: Speaker 1 is the first numbered voice, whether the
    /// provider counts from 0 (Deepgram) or 1 (Gemini), letters (AssemblyAI) or `speaker_1`.
    #[test]
    fn speakers_are_numbered_from_one_whatever_the_provider_uses() {
        let none = HashMap::new();
        let names = |list: &[&str]| {
            let t = ids(list);
            let map = speaker_names(&t, None, &none);
            list.iter().map(|id| map[*id].clone()).collect::<Vec<_>>()
        };
        assert_eq!(names(&["Speaker 0", "Speaker 1"]), ["Speaker 1", "Speaker 2"]);
        assert_eq!(names(&["Speaker 1", "Speaker 2"]), ["Speaker 1", "Speaker 2"]);
        assert_eq!(names(&["speaker_1", "speaker_2"]), ["Speaker 1", "Speaker 2"]);
        assert_eq!(names(&["Speaker A", "Speaker B"]), ["Speaker 1", "Speaker 2"]);
        assert_eq!(names(&["Channel 0", "Channel 1 Speaker 0", "Channel 1 Speaker 1"]), ["Me", "Remote 1", "Remote 2"]);
        assert_eq!(names(&["Sarah"]), ["Sarah"]);
    }
    use chrono::{TimeZone, Utc};
    use vx_core::ProviderVendor;

    fn seg(start: f64, end: f64, channel: Option<u8>, id: &str, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            index: 0,
            start_sec: start,
            end_sec: end,
            channel,
            speaker_id: id.into(),
            speaker_name: None,
            text: text.into(),
            confidence: None,
        }
    }

    fn meeting() -> Transcript {
        Transcript {
            provider: ProviderVendor::Deepgram,
            model_id: "nova-3".into(),
            language: Some("en".into()),
            duration_sec: 75.4,
            segments: vec![
                seg(1.0, 3.0, Some(0), "Channel 0", "Good morning."),
                seg(3.5, 5.0, Some(0), "Channel 0", "Let's start."),
                seg(
                    6.0,
                    9.0,
                    Some(1),
                    "Channel 1 Speaker 0",
                    "The budget is set.",
                ),
                seg(9.5, 12.0, Some(1), "Channel 1 Speaker 1", "I agree."),
                seg(13.0, 14.0, Some(1), "Channel 1 Speaker 0", "Good."),
                // Out of order on purpose: rendering sorts by time.
                seg(70.0, 72.0, Some(0), "Channel 0", "Thanks all."),
                seg(20.0, 22.0, Some(0), "Channel 0", "Next topic."),
            ],
            full_text: String::new(),
            created_at: Utc::now(),
        }
    }

    fn at() -> DateTime<FixedOffset> {
        FixedOffset::west_opt(5 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 11, 28, 16, 5, 0)
            .unwrap()
    }

    #[test]
    fn markdown_has_the_header_then_named_timestamped_paragraphs() {
        let names = HashMap::new();
        let header = DocHeader {
            title: "Quarterly # planning\n",
            started_at: at(),
            duration_sec: 75.4,
            source: source_label("chrome-extension:meeting"),
            host_name: Some(" Chris "),
            names: &names,
            invited: &[],
        };
        let md = render_markdown(&meeting(), &header);
        assert_eq!(
            md,
            "# Quarterly \\# planning\n\n\
             - **Date:** Saturday, 28 November 2026, 16:05 (UTC-05:00)\n\
             - **Duration:** 1 min 15 s\n\
             - **Participants:** Chris, Remote 1, Remote 2\n\
             - **Source:** Browser meeting (your microphone + the meeting tab)\n\n\
             ## Transcript\n\n\
             **[00:01] Chris:** Good morning. Let's start.\n\n\
             **[00:06] Remote 1:** The budget is set.\n\n\
             **[00:09] Remote 2:** I agree.\n\n\
             **[00:13] Remote 1:** Good.\n\n\
             **[00:20] Chris:** Next topic.\n\n\
             **[01:10] Chris:** Thanks all.\n"
        );
    }

    #[test]
    fn text_uses_the_same_names_and_mapped_invitees_replace_remote_labels() {
        let mut names = HashMap::new();
        names.insert("Channel 1 Speaker 0".to_owned(), "Dana Ortiz".to_owned());
        // Placeholders from the notes step never replace a readable label.
        names.insert(
            "Channel 1 Speaker 1".to_owned(),
            "Channel 1 Speaker 1".to_owned(),
        );
        names.insert("Channel 0".to_owned(), "Host".to_owned());
        let invited = vec!["Dana Ortiz".to_owned(), "Lee Park".to_owned()];
        let header = DocHeader {
            title: "",
            started_at: at(),
            duration_sec: 0.0,
            source: None,
            host_name: None,
            names: &names,
            invited: &invited,
        };
        let txt = render_text(&meeting(), &header);
        assert!(
            txt.starts_with(
                "Untitled recording\n==================\n\
                 Date: Saturday, 28 November 2026, 16:05 (UTC-05:00)\n\
                 Duration: 1 min 15 s\n\
                 Participants: Me, Dana Ortiz, Remote 2\n\
                 Invited: Dana Ortiz, Lee Park\n\n\
                 [00:01] Me: Good morning. Let's start.\n\n\
                 [00:06] Dana Ortiz: The budget is set.\n\n\
                 [00:09] Remote 2: I agree.\n"
            ),
            "{txt}"
        );
    }

    #[test]
    fn long_monologues_are_split_and_long_recordings_show_hours() {
        let long = (0..100).map(|_| "word").collect::<Vec<_>>().join(" ");
        let t = Transcript {
            duration_sec: 3700.0,
            segments: vec![
                seg(0.0, 30.0, None, "Speaker 0", &long),
                seg(30.5, 60.0, None, "Speaker 0", &long),
                seg(61.0, 62.0, None, "Speaker 0", "end."),
                seg(3650.0, 3651.0, None, "Speaker 1", "Bye."),
            ],
            ..meeting()
        };
        let names = HashMap::new();
        let paras = paragraphs(&t, None, &names);
        assert_eq!(paras.len(), 3, "{paras:?}");
        assert_eq!(paras[0].text.split_whitespace().count(), 200);
        assert_eq!(paras[1].text, "end.");
        let header = DocHeader {
            title: "Dictation",
            started_at: at(),
            duration_sec: 3700.0,
            source: None,
            host_name: None,
            names: &names,
            invited: &[],
        };
        let txt = render_text(&t, &header);
        assert!(txt.contains("Duration: 1 h 01 min\n"), "{txt}");
        assert!(txt.contains("[0:00:00] Speaker 1: word"), "{txt}");
        assert!(txt.contains("[1:00:50] Speaker 2: Bye."), "{txt}");
    }

    #[test]
    fn an_empty_transcript_says_no_speech_was_heard() {
        let names = HashMap::new();
        let header = DocHeader {
            title: "Call",
            started_at: at(),
            duration_sec: 4.0,
            source: None,
            host_name: None,
            names: &names,
            invited: &[],
        };
        let empty = Transcript {
            segments: vec![],
            ..meeting()
        };
        assert!(
            render_markdown(&empty, &header).ends_with("## Transcript\n\n_No speech was heard._\n")
        );
        assert!(
            render_text(&empty, &header).ends_with("Duration: 4 s\n\n(No speech was heard.)\n")
        );
    }
}

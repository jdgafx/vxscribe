//! Deepgram live streaming (Nova-3) for the browser extension: the listen URL, parsing of the
//! server's messages, the stitcher that keeps one timeline across reconnects, and the `.txt` /
//! `.md` transcript formatter.
//!
//! Timeline: every connection's timestamps start at 0 at the first audio it was sent. The daemon
//! starts a connection at an absolute offset (`begin_connection`), so `offset + t` is the time in
//! the whole recording. A reconnect replays audio from the earliest point any channel has not
//! finalized (`resume_point`), and words the earlier connection already finalized are dropped.

use chrono::{DateTime, FixedOffset, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vx_core::{ProviderVendor, Transcript, TranscriptSegment, VxError, VxResult};

pub const DEEPGRAM_LIVE_URL: &str = "wss://api.deepgram.com/v1/listen";
pub const LIVE_SAMPLE_RATE: u32 = 16_000;
pub const LIVE_MODEL: &str = "nova-3";

/// What the extension records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveMode {
    /// Two channels: 0 = this computer's microphone (me), 1 = the meeting tab (remote speakers).
    Meeting,
    /// One channel: the microphone only; diarization tells the voices in the room apart.
    Dictation,
    /// One channel: the microphone only, a long solo session ("Think out loud"). Saved like a
    /// meeting (prerecorded pass, autosave when abandoned) and written up instead of noted.
    Think,
}

impl LiveMode {
    pub fn channels(self) -> u8 {
        match self {
            Self::Meeting => 2,
            Self::Dictation | Self::Think => 1,
        }
    }
}

pub struct LiveQuery<'a> {
    pub model: &'a str,
    pub language: &'a str,
    pub channels: u8,
    pub sample_rate: u32,
    pub keyterms: &'a [String],
    /// Finals without smart_format's wait for a possibly unfinished entity (a time, a number, a date). Deepgram holds
    /// those up to 3 s of silence otherwise; `no_delay=true` "forces immediate finalization of streaming transcripts
    /// without waiting for entity completion" and may skip formatting them
    /// (https://developers.deepgram.com/docs/smart-format). On for dictation, where the words are wanted the moment
    /// the speaker stops; off for meetings, where nobody waits on the last words and formatting matters more.
    pub no_delay: bool,
}

/// The listen URL for raw interleaved 16-bit PCM: diarization, smart formatting, punctuation,
/// interim results, voice-activity events and endpointing on; one Deepgram channel per input.
/// Parameters as documented: endpointing = ms of silence before a final (https://developers.deepgram.com/docs/endpointing);
/// utterance_end_ms 1000-5000, needs interim_results (https://developers.deepgram.com/docs/utterance-end).
pub fn deepgram_live_url(query: &LiveQuery<'_>) -> String {
    let mut pairs: Vec<(&str, String)> = vec![
        ("model", query.model.to_owned()),
        ("language", query.language.to_owned()),
        ("encoding", "linear16".to_owned()),
        ("sample_rate", query.sample_rate.to_string()),
        ("channels", query.channels.to_string()),
        ("multichannel", (query.channels > 1).to_string()),
        ("diarize", "true".to_owned()),
        ("smart_format", "true".to_owned()),
        ("punctuate", "true".to_owned()),
        ("interim_results", "true".to_owned()),
        ("vad_events", "true".to_owned()),
        ("endpointing", "300".to_owned()),
        // Needs interim_results; marks the end of an utterance even when noise keeps endpointing open.
        ("utterance_end_ms", "1000".to_owned()),
    ];
    if query.no_delay {
        pairs.push(("no_delay", "true".to_owned()));
    }
    for term in query
        .keyterms
        .iter()
        .filter(|t| !t.trim().is_empty())
        .take(50)
    {
        pairs.push(("keyterm", term.trim().to_owned()));
    }
    reqwest::Url::parse_with_params(DEEPGRAM_LIVE_URL, &pairs)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| DEEPGRAM_LIVE_URL.to_owned())
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveWord {
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub speaker: Option<u32>,
    pub confidence: Option<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveResult {
    pub channel: u8,
    pub start: f64,
    pub duration: f64,
    pub is_final: bool,
    pub speech_final: bool,
    pub words: Vec<LiveWord>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    Results(LiveResult),
    SpeechStarted { channel: u8, timestamp: f64 },
    UtteranceEnd { channel: u8, last_word_end: f64 },
    Metadata { request_id: String, duration: f64 },
    Error { description: String },
    Other(String),
}

fn first_channel(value: Option<&Value>) -> u8 {
    value
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_u64)
        .map_or(0, |c| c.min(u64::from(u8::MAX)) as u8)
}

/// Parse one text message from Deepgram's live socket.
pub fn parse_live_message(text: &str) -> VxResult<LiveEvent> {
    let bad = || VxError::Provider {
        provider: ProviderVendor::Deepgram.as_str().to_owned(),
        detail: "live stream sent a message that is not JSON".to_owned(),
    };
    let value: Value = serde_json::from_str(text).map_err(|_| bad())?;
    let f = |key: &str| value.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(match kind {
        "Results" => {
            let words = value
                .pointer("/channel/alternatives/0/words")
                .and_then(Value::as_array)
                .map(|words| {
                    words
                        .iter()
                        .filter_map(|w| {
                            let text = w
                                .get("punctuated_word")
                                .or_else(|| w.get("word"))
                                .and_then(Value::as_str)?
                                .to_owned();
                            Some(LiveWord {
                                start: w.get("start")?.as_f64()?,
                                end: w.get("end")?.as_f64()?,
                                text,
                                speaker: w.get("speaker").and_then(Value::as_u64).map(|s| s as u32),
                                confidence: w
                                    .get("confidence")
                                    .and_then(Value::as_f64)
                                    .map(|c| c as f32),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            LiveEvent::Results(LiveResult {
                channel: first_channel(value.get("channel_index")),
                start: f("start"),
                duration: f("duration"),
                is_final: value.get("is_final").and_then(Value::as_bool) == Some(true),
                speech_final: value.get("speech_final").and_then(Value::as_bool) == Some(true),
                words,
            })
        }
        "SpeechStarted" => LiveEvent::SpeechStarted {
            channel: first_channel(value.get("channel")),
            timestamp: f("timestamp"),
        },
        "UtteranceEnd" => LiveEvent::UtteranceEnd {
            channel: first_channel(value.get("channel")),
            last_word_end: f("last_word_end"),
        },
        "Metadata" => LiveEvent::Metadata {
            request_id: value
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            duration: f("duration"),
        },
        "Error" => LiveEvent::Error {
            description: value
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_owned(),
        },
        other => LiveEvent::Other(other.to_owned()),
    })
}

/// A run of words by one speaker on one channel, in absolute recording time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LivePiece {
    pub channel: u8,
    pub speaker: Option<u32>,
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub confidence: Option<f32>,
}

/// One finalized Deepgram result as the daemon saves it (one JSON line each): which channel, up
/// to where that channel is now final, and the new words.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommittedResult {
    pub channel: u8,
    pub committed_until: f64,
    pub pieces: Vec<LivePiece>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stitched {
    Final(CommittedResult),
    Interim { channel: u8, pieces: Vec<LivePiece> },
}

#[derive(Debug, Clone)]
pub struct Stitcher {
    offset: f64,
    committed: Vec<f64>,
    pieces: Vec<LivePiece>,
}

impl Stitcher {
    pub fn new(channels: u8) -> Self {
        Self {
            offset: 0.0,
            committed: vec![0.0; usize::from(channels.max(1))],
            pieces: Vec::new(),
        }
    }

    /// Rebuild from saved results (daemon restart or a session picked up again).
    pub fn restore(channels: u8, saved: impl IntoIterator<Item = CommittedResult>) -> Self {
        let mut stitcher = Self::new(channels);
        for result in saved {
            stitcher.record(result);
        }
        stitcher
    }

    /// A new Deepgram connection whose first audio is at `offset_sec` of the recording.
    pub fn begin_connection(&mut self, offset_sec: f64) {
        self.offset = offset_sec.max(0.0);
    }

    /// Where a new connection must start so no channel misses audio it has not finalized.
    pub fn resume_point(&self) -> f64 {
        self.committed.iter().copied().fold(f64::INFINITY, f64::min)
    }

    pub fn committed(&self, channel: u8) -> f64 {
        self.committed
            .get(usize::from(channel))
            .copied()
            .unwrap_or(0.0)
    }

    pub fn pieces(&self) -> &[LivePiece] {
        &self.pieces
    }

    fn record(&mut self, result: CommittedResult) {
        if let Some(c) = self.committed.get_mut(usize::from(result.channel)) {
            *c = c.max(result.committed_until);
            self.pieces.extend(result.pieces);
        }
    }

    /// Place a result on the recording's timeline. Finals are recorded (and returned so the
    /// caller can save them); words a previous connection already finalized are dropped.
    pub fn apply(&mut self, result: &LiveResult) -> Option<Stitched> {
        let channel = result.channel;
        let committed = *self.committed.get(usize::from(channel))?;
        let offset = self.offset;
        let words: Vec<LiveWord> = result
            .words
            .iter()
            .map(|w| LiveWord {
                start: offset + w.start,
                end: offset + w.end,
                ..w.clone()
            })
            // A word whose middle is before the committed point was in an earlier final.
            .filter(|w| (w.start + w.end) / 2.0 >= committed)
            .collect();
        let pieces = group_words(channel, &words);
        if !result.is_final {
            return Some(Stitched::Interim { channel, pieces });
        }
        let committed_until = (offset + result.start + result.duration).max(committed);
        let saved = CommittedResult {
            channel,
            committed_until,
            pieces,
        };
        self.record(saved.clone());
        Some(Stitched::Final(saved))
    }

    /// The whole recording as a [`Transcript`], in time order, with the speaker ids the rest of
    /// the app uses: meeting `Channel 0` (me) and `Channel 1 Speaker n`; dictation `Speaker n`.
    pub fn to_transcript(&self, mode: LiveMode, duration_sec: f64) -> Transcript {
        let mut pieces: Vec<&LivePiece> = self.pieces.iter().collect();
        pieces.sort_by(|a, b| a.start.total_cmp(&b.start));
        let segments: Vec<TranscriptSegment> = pieces
            .into_iter()
            .enumerate()
            .map(|(index, p)| TranscriptSegment {
                index,
                start_sec: p.start,
                end_sec: p.end,
                channel: (mode == LiveMode::Meeting).then_some(p.channel),
                speaker_id: match (mode, p.channel, p.speaker) {
                    (LiveMode::Meeting, 0, _) => "Channel 0".to_owned(),
                    (LiveMode::Meeting, c, Some(n)) => format!("Channel {c} Speaker {n}"),
                    (LiveMode::Meeting, c, None) => format!("Channel {c}"),
                    (LiveMode::Dictation | LiveMode::Think, _, n) => {
                        format!("Speaker {}", n.unwrap_or(0))
                    }
                },
                speaker_name: None,
                text: p.text.clone(),
                confidence: p.confidence,
            })
            .collect();
        let full_text = segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        Transcript {
            provider: ProviderVendor::Deepgram,
            model_id: LIVE_MODEL.to_owned(),
            language: Some("en".to_owned()),
            duration_sec,
            segments,
            full_text,
            created_at: Utc::now(),
        }
    }
}

fn group_words(channel: u8, words: &[LiveWord]) -> Vec<LivePiece> {
    let mut pieces: Vec<LivePiece> = Vec::new();
    let mut confidences: Vec<Vec<f32>> = Vec::new();
    for word in words {
        match pieces.last_mut() {
            Some(last) if last.speaker == word.speaker => {
                last.end = word.end;
                last.text.push(' ');
                last.text.push_str(&word.text);
            }
            _ => {
                pieces.push(LivePiece {
                    channel,
                    speaker: word.speaker,
                    start: word.start,
                    end: word.end,
                    text: word.text.clone(),
                    confidence: None,
                });
                confidences.push(Vec::new());
            }
        }
        if let (Some(c), Some(list)) = (word.confidence, confidences.last_mut()) {
            list.push(c);
        }
    }
    for (piece, list) in pieces.iter_mut().zip(confidences) {
        if !list.is_empty() {
            piece.confidence = Some(list.iter().sum::<f32>() / list.len() as f32);
        }
    }
    pieces
}

/// The name a reader sees for a segment's speaker.
pub fn speaker_label(segment: &TranscriptSegment) -> String {
    let id = segment.speaker_id.as_str();
    if let Some(name) = segment
        .speaker_name
        .as_deref()
        .filter(|n| !n.trim().is_empty())
    {
        return name.to_owned();
    }
    if id.eq_ignore_ascii_case("Channel 0") {
        return "Me".to_owned();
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

/// What the transcript header says about the recording.
pub struct TranscriptHeader<'a> {
    pub title: &'a str,
    /// When recording started, in the reader's time zone.
    pub started_at: DateTime<FixedOffset>,
    pub mode: LiveMode,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Paragraph {
    pub speaker: String,
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// Consecutive segments by the same speaker, less than `MERGE_GAP_SEC` apart, read as one
/// paragraph.
pub const MERGE_GAP_SEC: f64 = 2.0;

pub fn paragraphs(transcript: &Transcript) -> Vec<Paragraph> {
    let mut out: Vec<Paragraph> = Vec::new();
    for segment in &transcript.segments {
        let text = segment.text.trim();
        if text.is_empty() {
            continue;
        }
        let speaker = speaker_label(segment);
        match out.last_mut() {
            Some(last)
                if last.speaker == speaker && segment.start_sec - last.end <= MERGE_GAP_SEC =>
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
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn speakers_in_order(paragraphs: &[Paragraph]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for p in paragraphs {
        if !seen.contains(&p.speaker) {
            seen.push(p.speaker.clone());
        }
    }
    seen
}

fn source_line(mode: LiveMode) -> &'static str {
    match mode {
        LiveMode::Meeting => "meeting (microphone = Me, tab audio = remote speakers)",
        LiveMode::Dictation => "dictation (microphone)",
        LiveMode::Think => "think out loud (microphone)",
    }
}

fn one_line(title: &str) -> String {
    let t: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let t = t.trim();
    if t.is_empty() {
        "Untitled recording".to_owned()
    } else {
        t.to_owned()
    }
}

/// Plain-text transcript: a short header, then `[mm:ss] Speaker: text` paragraphs.
pub fn render_txt(transcript: &Transcript, header: &TranscriptHeader<'_>) -> String {
    let paras = paragraphs(transcript);
    let hours = transcript.duration_sec >= 3600.0;
    let mut out = format!(
        "{}\nRecorded {} | Duration {} | {}\n",
        one_line(header.title),
        header.started_at.format("%Y-%m-%d %H:%M (UTC%:z)"),
        stamp(transcript.duration_sec, hours),
        source_line(header.mode),
    );
    let speakers = speakers_in_order(&paras);
    if !speakers.is_empty() {
        out.push_str(&format!("Speakers: {}\n", speakers.join(", ")));
    }
    out.push('\n');
    if paras.is_empty() {
        out.push_str("(No speech was heard.)\n");
    }
    for p in &paras {
        out.push_str(&format!(
            "[{}] {}: {}\n\n",
            stamp(p.start, hours),
            p.speaker,
            p.text
        ));
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

/// Markdown transcript: title, a details list, then bold `[mm:ss] Speaker:` paragraphs.
pub fn render_md(transcript: &Transcript, header: &TranscriptHeader<'_>) -> String {
    let paras = paragraphs(transcript);
    let hours = transcript.duration_sec >= 3600.0;
    let mut out = format!(
        "# {}\n\n- **Recorded:** {}\n- **Duration:** {}\n- **Source:** VX Scribe Chrome extension, {}\n",
        one_line(header.title).replace('#', "\\#"),
        header.started_at.format("%Y-%m-%d %H:%M (UTC%:z)"),
        stamp(transcript.duration_sec, hours),
        source_line(header.mode),
    );
    let speakers = speakers_in_order(&paras);
    if !speakers.is_empty() {
        out.push_str(&format!("- **Speakers:** {}\n", speakers.join(", ")));
    }
    out.push_str("\n## Transcript\n\n");
    if paras.is_empty() {
        out.push_str("_No speech was heard._\n");
    }
    for p in &paras {
        out.push_str(&format!(
            "**[{}] {}:** {}\n\n",
            stamp(p.start, hours),
            p.speaker,
            p.text
        ));
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn word(start: f64, end: f64, text: &str, speaker: u32) -> serde_json::Value {
        serde_json::json!({"word": text.to_lowercase(), "punctuated_word": text, "start": start,
            "end": end, "confidence": 0.9, "speaker": speaker, "speaker_confidence": 0.5})
    }

    /// The shape Deepgram sends for a live result (channel_index is [channel, channels]).
    fn results(
        channel: u8,
        start: f64,
        duration: f64,
        is_final: bool,
        words: Vec<Value>,
    ) -> String {
        let transcript = words
            .iter()
            .map(|w| w["punctuated_word"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
            .join(" ");
        serde_json::json!({
            "type": "Results", "channel_index": [channel, 2], "duration": duration, "start": start,
            "is_final": is_final, "speech_final": is_final, "from_finalize": false,
            "channel": {"alternatives": [{"transcript": transcript, "confidence": 0.98, "words": words}]},
            "metadata": {"request_id": "r", "model_info": {"name": "general-nova-3", "version": "x", "arch": "nova-3"}, "model_uuid": "u"}
        })
        .to_string()
    }

    fn apply(stitcher: &mut Stitcher, msg: &str) -> Stitched {
        match parse_live_message(msg).unwrap() {
            LiveEvent::Results(r) => stitcher.apply(&r).unwrap(),
            other => panic!("not results: {other:?}"),
        }
    }

    #[test]
    fn live_url_streams_raw_stereo_pcm_with_diarization_and_vad() {
        let terms = vec!["Acme Corp".to_owned(), " ".to_owned()];
        let url = deepgram_live_url(&LiveQuery {
            model: "nova-3",
            language: "en",
            channels: 2,
            sample_rate: 16_000,
            keyterms: &terms,
            no_delay: false,
        });
        let parsed = reqwest::Url::parse(&url).unwrap();
        assert_eq!(parsed.host_str(), Some("api.deepgram.com"));
        assert_eq!(parsed.scheme(), "wss");
        let q: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        let get = |k: &str| {
            q.iter()
                .filter(|(a, _)| a == k)
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
        };
        for (k, v) in [
            ("model", "nova-3"),
            ("encoding", "linear16"),
            ("sample_rate", "16000"),
            ("channels", "2"),
            ("multichannel", "true"),
            ("diarize", "true"),
            ("smart_format", "true"),
            ("punctuate", "true"),
            ("interim_results", "true"),
            ("vad_events", "true"),
            ("endpointing", "300"),
            ("utterance_end_ms", "1000"),
        ] {
            assert_eq!(get(k), [v], "{k}");
        }
        assert_eq!(get("keyterm"), ["Acme Corp"], "blank keyterms are not sent");
        assert!(
            !url.contains("utterances="),
            "utterances is prerecorded-only"
        );
        assert!(
            get("no_delay").is_empty(),
            "a meeting keeps smart_format's entity wait"
        );

        let mono = deepgram_live_url(&LiveQuery {
            model: "nova-3",
            language: "en",
            channels: 1,
            sample_rate: 16_000,
            keyterms: &[],
            no_delay: true,
        });
        assert!(mono.contains("channels=1") && mono.contains("multichannel=false"));
        assert!(
            mono.contains("no_delay=true"),
            "dictation finals do not wait up to 3 s on a number"
        );
    }

    #[test]
    fn parses_every_live_message_kind() {
        let msg = results(1, 2.0, 1.5, true, vec![word(2.1, 2.4, "Hello,", 1)]);
        let LiveEvent::Results(r) = parse_live_message(&msg).unwrap() else {
            panic!()
        };
        assert_eq!(
            (r.channel, r.start, r.duration, r.is_final),
            (1, 2.0, 1.5, true)
        );
        assert_eq!(r.words[0].text, "Hello,");
        assert_eq!(r.words[0].speaker, Some(1));

        assert_eq!(
            parse_live_message(r#"{"type":"SpeechStarted","channel":[1,2],"timestamp":3.5}"#)
                .unwrap(),
            LiveEvent::SpeechStarted {
                channel: 1,
                timestamp: 3.5
            }
        );
        assert_eq!(
            parse_live_message(r#"{"type":"UtteranceEnd","channel":[0,2],"last_word_end":4.25}"#)
                .unwrap(),
            LiveEvent::UtteranceEnd {
                channel: 0,
                last_word_end: 4.25
            }
        );
        assert_eq!(
            parse_live_message(
                r#"{"type":"Metadata","request_id":"abc","duration":9.0,"channels":2}"#
            )
            .unwrap(),
            LiveEvent::Metadata {
                request_id: "abc".into(),
                duration: 9.0
            }
        );
        assert_eq!(
            parse_live_message(r#"{"type":"Error","variant":"x","description":"bad audio"}"#)
                .unwrap(),
            LiveEvent::Error {
                description: "bad audio".into()
            }
        );
        assert!(parse_live_message("not json").is_err());
    }

    #[test]
    fn interim_results_are_shown_but_only_finals_are_kept() {
        let mut s = Stitcher::new(2);
        let interim = apply(
            &mut s,
            &results(0, 0.0, 1.0, false, vec![word(0.2, 0.5, "Hi", 0)]),
        );
        assert!(
            matches!(interim, Stitched::Interim { channel: 0, ref pieces } if pieces[0].text == "Hi")
        );
        assert!(s.pieces().is_empty());
        assert_eq!(s.committed(0), 0.0);

        apply(
            &mut s,
            &results(
                0,
                0.0,
                1.2,
                true,
                vec![word(0.2, 0.5, "Hi", 0), word(0.6, 1.0, "there.", 0)],
            ),
        );
        assert_eq!(s.pieces().len(), 1);
        assert_eq!(s.pieces()[0].text, "Hi there.");
        assert_eq!(s.committed(0), 1.2);
        assert_eq!(s.resume_point(), 0.0, "channel 1 has finalized nothing yet");
    }

    #[test]
    fn a_reconnect_continues_the_timeline_without_losing_or_repeating_words() {
        let mut s = Stitcher::new(2);
        s.begin_connection(0.0);
        apply(
            &mut s,
            &results(
                0,
                0.0,
                3.0,
                true,
                vec![word(0.5, 1.0, "One", 0), word(2.0, 2.8, "two.", 0)],
            ),
        );
        apply(
            &mut s,
            &results(1, 0.0, 2.0, true, vec![word(0.4, 1.2, "Alpha.", 0)]),
        );
        // Connection drops. Channel 1 finalized less, so audio is replayed from 2.0 s.
        assert_eq!(s.resume_point(), 2.0);
        s.begin_connection(2.0);
        // The new connection hears channel 0's "two." again (now at 0.0-0.8 of its own clock).
        apply(
            &mut s,
            &results(
                0,
                0.0,
                2.5,
                true,
                vec![word(0.0, 0.8, "two.", 0), word(1.5, 2.0, "Three.", 0)],
            ),
        );
        apply(
            &mut s,
            &results(1, 0.0, 2.5, true, vec![word(0.5, 1.5, "Beta.", 1)]),
        );

        let t = s.to_transcript(LiveMode::Meeting, 4.5);
        let lines: Vec<(f64, &str, &str)> = t
            .segments
            .iter()
            .map(|seg| (seg.start_sec, seg.speaker_id.as_str(), seg.text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [
                (0.4, "Channel 1 Speaker 0", "Alpha."),
                (0.5, "Channel 0", "One two."),
                (2.5, "Channel 1 Speaker 1", "Beta."),
                (3.5, "Channel 0", "Three."),
            ]
        );
        assert_eq!(s.committed(0), 4.5);
        assert_eq!(s.committed(1), 4.5);
    }

    #[test]
    fn saved_results_restore_the_same_state_after_a_restart() {
        let mut s = Stitcher::new(1);
        let mut saved = Vec::new();
        for msg in [
            results(
                0,
                0.0,
                2.0,
                true,
                vec![word(0.1, 0.9, "First", 0), word(1.0, 1.5, "line.", 1)],
            ),
            results(0, 2.0, 2.0, true, vec![]),
        ] {
            if let Stitched::Final(c) = apply(&mut s, &msg) {
                // What the daemon writes to finals.jsonl, read back.
                saved.push(
                    serde_json::from_str::<CommittedResult>(&serde_json::to_string(&c).unwrap())
                        .unwrap(),
                );
            }
        }
        let restored = Stitcher::restore(1, saved);
        assert_eq!(restored.pieces(), s.pieces());
        assert_eq!(
            restored.resume_point(),
            4.0,
            "a final with no words still moves the point"
        );
        let t = restored.to_transcript(LiveMode::Dictation, 4.0);
        assert_eq!(t.segments[0].speaker_id, "Speaker 0");
        assert_eq!(t.segments[1].speaker_id, "Speaker 1");
        assert_eq!(
            t.segments[0].channel, None,
            "dictation keeps diarized speakers apart"
        );
        assert_eq!(t.full_text, "First line.");
    }

    fn seg(
        start: f64,
        end: f64,
        speaker: &str,
        channel: Option<u8>,
        text: &str,
    ) -> TranscriptSegment {
        TranscriptSegment {
            index: 0,
            start_sec: start,
            end_sec: end,
            channel,
            speaker_id: speaker.into(),
            speaker_name: None,
            text: text.into(),
            confidence: None,
        }
    }

    fn header(mode: LiveMode) -> TranscriptHeader<'static> {
        TranscriptHeader {
            title: "Weekly sync\n",
            started_at: FixedOffset::west_opt(5 * 3600)
                .unwrap()
                .with_ymd_and_hms(2026, 11, 27, 15, 30, 0)
                .unwrap(),
            mode,
        }
    }

    fn meeting() -> Transcript {
        Transcript {
            provider: ProviderVendor::Deepgram,
            model_id: "nova-3".into(),
            language: Some("en".into()),
            duration_sec: 75.0,
            segments: vec![
                seg(1.0, 2.0, "Channel 0", Some(0), "Hi all."),
                seg(2.5, 4.0, "Channel 0", Some(0), " Let's start. "),
                seg(5.0, 9.0, "Channel 1 Speaker 0", Some(1), "Sounds good."),
                seg(9.5, 10.0, "Channel 1 Speaker 1", Some(1), "Agreed."),
                seg(
                    15.0,
                    16.0,
                    "Channel 1 Speaker 1",
                    Some(1),
                    "One more thing.",
                ),
                seg(65.0, 66.0, "Channel 0", Some(0), "Thanks."),
                seg(70.0, 70.5, "Channel 0", Some(0), "   "),
            ],
            full_text: String::new(),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn speakers_read_as_me_and_numbered_remote_voices() {
        assert_eq!(
            speaker_label(&seg(0.0, 1.0, "Channel 0", Some(0), "")),
            "Me"
        );
        assert_eq!(
            speaker_label(&seg(0.0, 1.0, "Channel 1 Speaker 0", Some(1), "")),
            "Remote 1"
        );
        assert_eq!(
            speaker_label(&seg(0.0, 1.0, "Channel 1", Some(1), "")),
            "Remote"
        );
        assert_eq!(
            speaker_label(&seg(0.0, 1.0, "Speaker 2", None, "")),
            "Speaker 3"
        );
        let mut named = seg(0.0, 1.0, "Channel 1 Speaker 0", Some(1), "");
        named.speaker_name = Some("Dana".into());
        assert_eq!(speaker_label(&named), "Dana");
    }

    #[test]
    fn txt_export_has_a_header_and_one_paragraph_per_turn() {
        let txt = render_txt(&meeting(), &header(LiveMode::Meeting));
        assert_eq!(
            txt,
            "Weekly sync\n\
             Recorded 2026-11-27 15:30 (UTC-05:00) | Duration 01:15 | meeting (microphone = Me, tab audio = remote speakers)\n\
             Speakers: Me, Remote 1, Remote 2\n\
             \n\
             [00:01] Me: Hi all. Let's start.\n\
             \n\
             [00:05] Remote 1: Sounds good.\n\
             \n\
             [00:09] Remote 2: Agreed.\n\
             \n\
             [00:15] Remote 2: One more thing.\n\
             \n\
             [01:05] Me: Thanks.\n"
        );
    }

    #[test]
    fn md_export_uses_bold_stamps_and_hours_for_long_recordings() {
        let mut long = meeting();
        long.duration_sec = 3725.0;
        long.segments
            .push(seg(3700.0, 3701.0, "Channel 0", Some(0), "Bye."));
        let md = render_md(&long, &header(LiveMode::Meeting));
        assert!(md.starts_with("# Weekly sync\n\n- **Recorded:** 2026-11-27 15:30 (UTC-05:00)\n- **Duration:** 01:02:05\n"), "{md}");
        assert!(md.contains("- **Speakers:** Me, Remote 1, Remote 2\n\n## Transcript\n\n"));
        assert!(md.contains("**[00:00:01] Me:** Hi all. Let's start.\n\n"));
        assert!(md.ends_with("**[01:01:40] Me:** Bye.\n"));

        let empty = Transcript {
            segments: vec![],
            ..meeting()
        };
        assert!(render_md(&empty, &header(LiveMode::Dictation)).contains("_No speech was heard._"));
        assert!(
            render_txt(&empty, &header(LiveMode::Dictation)).contains("(No speech was heard.)")
        );
    }
}

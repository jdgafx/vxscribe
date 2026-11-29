//! Speech the live transcript heard and the prerecorded pass left out.
//!
//! A meeting recorded through the extension gets a live transcript, then a prerecorded pass over
//! the whole file replaces it (better words, one diarization for the whole meeting). Deepgram's
//! prerecorded model sometimes drops a whole utterance that it transcribes fine on its own (seen
//! with the last line of a meeting). Losing a line the live transcript already had is worse than
//! the small wording differences, so every live segment that no prerecorded segment on the same
//! channel covers is kept.

use std::collections::BTreeMap;

use crate::types::{Transcript, TranscriptSegment};

/// Seconds a prerecorded segment may start late or end early and still cover a live one.
const SLACK_SEC: f64 = 0.3;
/// Shorter live segments ("Yeah.") are left out: too likely to be a mishearing of noise.
const MIN_WORDS: usize = 2;

fn overlap(a: &TranscriptSegment, b: &TranscriptSegment) -> f64 {
    (a.end_sec.min(b.end_sec) - a.start_sec.max(b.start_sec)).max(0.0)
}

fn word_count(text: &str) -> usize {
    text.split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .count()
}

/// Adds to `transcript` each `live` segment that no segment of `transcript` on the same channel
/// overlaps. The added segment takes the speaker the same live speaker overlapped most in
/// `transcript` (so diarization labels stay consistent), else its live label. Returns how many
/// segments were added.
pub fn fill_from_live(transcript: &mut Transcript, live: &Transcript) -> usize {
    // live speaker (channel, id) -> seconds overlapped with each prerecorded speaker
    let mut votes: BTreeMap<(Option<u8>, &str), BTreeMap<&str, f64>> = BTreeMap::new();
    for l in &live.segments {
        for p in transcript
            .segments
            .iter()
            .filter(|p| p.channel == l.channel)
        {
            let o = overlap(l, p);
            if o > 0.0 {
                *votes
                    .entry((l.channel, l.speaker_id.as_str()))
                    .or_default()
                    .entry(p.speaker_id.as_str())
                    .or_default() += o;
            }
        }
    }
    let speaker_for = |l: &TranscriptSegment| -> String {
        votes
            .get(&(l.channel, l.speaker_id.as_str()))
            .and_then(|v| {
                v.iter()
                    .max_by(|a, b| a.1.total_cmp(b.1))
                    .map(|(id, _)| (*id).to_owned())
            })
            .unwrap_or_else(|| l.speaker_id.clone())
    };
    let missing: Vec<TranscriptSegment> = live
        .segments
        .iter()
        .filter(|l| word_count(&l.text) >= MIN_WORDS)
        .filter(|l| {
            !transcript.segments.iter().any(|p| {
                p.channel == l.channel
                    && p.start_sec < l.end_sec - SLACK_SEC
                    && l.start_sec + SLACK_SEC < p.end_sec
            })
        })
        .map(|l| TranscriptSegment {
            speaker_id: speaker_for(l),
            ..l.clone()
        })
        .collect();
    if missing.is_empty() {
        return 0;
    }
    let added = missing.len();
    transcript.segments.extend(missing);
    transcript
        .segments
        .sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    for (i, s) in transcript.segments.iter_mut().enumerate() {
        s.index = i;
    }
    transcript.full_text = transcript
        .segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    added
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::types::ProviderVendor;

    fn seg(channel: u8, start: f64, end: f64, speaker: &str, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            index: 0,
            start_sec: start,
            end_sec: end,
            channel: Some(channel),
            speaker_id: speaker.into(),
            speaker_name: None,
            text: text.into(),
            confidence: None,
        }
    }

    fn transcript(segments: Vec<TranscriptSegment>) -> Transcript {
        Transcript {
            provider: ProviderVendor::Deepgram,
            model_id: "nova-3".into(),
            language: None,
            duration_sec: 60.0,
            full_text: segments
                .iter()
                .map(|s| s.text.clone())
                .collect::<Vec<_>>()
                .join(" "),
            segments,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn keeps_a_last_line_the_prerecorded_pass_dropped_with_its_speaker() {
        // The live stream labels the remote voices 0 and 1; the prerecorded pass, 1 and 0.
        let live = transcript(vec![
            seg(
                1,
                7.0,
                13.0,
                "Channel 1 Speaker 0",
                "The marketing budget is forty two thousand dollars.",
            ),
            seg(
                1,
                15.0,
                19.0,
                "Channel 1 Speaker 1",
                "The booth is reserved.",
            ),
            seg(
                0,
                44.9,
                48.9,
                "Channel 0 Speaker 0",
                "Perfect. Let's meet again next Tuesday.",
            ),
            seg(
                1,
                49.0,
                52.6,
                "Channel 1 Speaker 0",
                "Thanks everyone. Talk to you on Tuesday.",
            ),
        ]);
        let mut pre = transcript(vec![
            seg(
                1,
                7.1,
                12.9,
                "Channel 1 Speaker 1",
                "The marketing budget is $42,000.",
            ),
            seg(
                1,
                15.1,
                18.8,
                "Channel 1 Speaker 0",
                "The booth is reserved.",
            ),
            seg(
                0,
                44.9,
                48.8,
                "Channel 0 Speaker 0",
                "Perfect. Let's meet again next Tuesday.",
            ),
        ]);
        assert_eq!(fill_from_live(&mut pre, &live), 1);
        let last = pre.segments.last().unwrap();
        assert_eq!(last.text, "Thanks everyone. Talk to you on Tuesday.");
        assert_eq!(
            last.speaker_id, "Channel 1 Speaker 1",
            "mapped to the prerecorded label"
        );
        assert_eq!(last.index, 3);
        assert!(pre.full_text.ends_with("Talk to you on Tuesday."));
    }

    #[test]
    fn adds_nothing_when_every_line_is_covered_or_too_short() {
        let live = transcript(vec![
            seg(0, 1.0, 3.0, "Channel 0 Speaker 0", "Good morning everyone."),
            seg(1, 3.5, 4.0, "Channel 1 Speaker 0", "Yes."),
        ]);
        let mut pre = transcript(vec![seg(
            0,
            1.1,
            2.9,
            "Channel 0 Speaker 0",
            "Good morning, everyone.",
        )]);
        let before = pre.full_text.clone();
        assert_eq!(fill_from_live(&mut pre, &live), 0);
        assert_eq!(pre.full_text, before);
    }

    #[test]
    fn a_line_on_the_other_channel_does_not_cover_it() {
        let live = transcript(vec![seg(
            1,
            10.0,
            14.0,
            "Channel 1 Speaker 0",
            "I can confirm that.",
        )]);
        let mut pre = transcript(vec![seg(
            0,
            10.0,
            14.0,
            "Channel 0 Speaker 0",
            "I can confirm that.",
        )]);
        assert_eq!(fill_from_live(&mut pre, &live), 1);
        assert_eq!(pre.segments[1].channel, Some(1));
        assert_eq!(
            pre.segments[1].speaker_id, "Channel 1 Speaker 0",
            "no overlap to map from: live label"
        );
    }
}

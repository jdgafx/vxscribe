//! Transcript-level speaker bleed removal. Remote speech played through speakers also reaches
//! the mic, so multichannel STT can transcribe it on both channels. Drop the mic copy.

use std::collections::BTreeSet;

use crate::types::{Transcript, TranscriptSegment};

fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    let union = a.union(b).count();
    if union == 0 {
        return 0.0;
    }
    a.intersection(b).count() as f64 / union as f64
}

/// Drops each mic (channel 0) segment that lies within `window_sec` of a monitor (channel 1)
/// segment whose word set matches at `min_jaccard` or better. Returns how many were dropped.
pub fn dedupe_mic_bleed(transcript: &mut Transcript, window_sec: f64, min_jaccard: f64) -> usize {
    let monitor: Vec<(&TranscriptSegment, BTreeSet<String>)> = transcript
        .segments
        .iter()
        .filter(|s| s.channel == Some(1))
        .map(|s| (s, words(&s.text)))
        .collect();
    let mut drop_index = BTreeSet::new();
    for mic in transcript.segments.iter().filter(|s| s.channel == Some(0)) {
        let mic_words = words(&mic.text);
        let twin = monitor.iter().find(|(m, m_words)| {
            mic.start_sec < m.end_sec + window_sec
                && m.start_sec < mic.end_sec + window_sec
                && jaccard(&mic_words, m_words) >= min_jaccard
        });
        if let Some((m, _)) = twin {
            tracing::debug!(
                mic = %mic.text, monitor = %m.text,
                "dropping mic segment that duplicates monitor speech"
            );
            drop_index.insert(mic.index);
        }
    }
    if drop_index.is_empty() {
        return 0;
    }
    transcript
        .segments
        .retain(|s| !(s.channel == Some(0) && drop_index.contains(&s.index)));
    for (i, s) in transcript.segments.iter_mut().enumerate() {
        s.index = i;
    }
    transcript.full_text = transcript
        .segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    drop_index.len()
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::types::ProviderVendor;

    fn seg(channel: u8, start: f64, end: f64, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            index: 0,
            start_sec: start,
            end_sec: end,
            channel: Some(channel),
            speaker_id: format!("Channel {channel}"),
            speaker_name: None,
            text: text.into(),
            confidence: None,
        }
    }

    fn transcript(mut segments: Vec<TranscriptSegment>) -> Transcript {
        for (i, s) in segments.iter_mut().enumerate() {
            s.index = i;
        }
        Transcript {
            provider: ProviderVendor::Deepgram,
            model_id: "fake".into(),
            language: None,
            duration_sec: 30.0,
            segments,
            full_text: String::new(),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn remote_speech_bleeding_into_the_mic_is_transcribed_once() {
        let mut t = transcript(vec![
            seg(1, 2.0, 5.0, "We should ship the receptionist on Tuesday."),
            seg(0, 2.3, 5.2, "we should ship the receptionist on tuesday"),
            seg(0, 8.0, 9.0, "Sounds good to me."),
        ]);
        assert_eq!(dedupe_mic_bleed(&mut t, 1.5, 0.6), 1);
        let texts: Vec<_> = t.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "We should ship the receptionist on Tuesday.",
                "Sounds good to me."
            ]
        );
        assert_eq!(t.segments[1].index, 1);
        assert_eq!(t.full_text, texts.join(" "));
    }

    #[test]
    fn local_speaker_quoting_the_remote_one_later_is_kept() {
        let mut t = transcript(vec![
            seg(1, 2.0, 5.0, "We should ship the receptionist on Tuesday."),
            seg(0, 6.6, 9.0, "We should ship the receptionist on Tuesday."),
        ]);
        assert_eq!(dedupe_mic_bleed(&mut t, 1.5, 0.6), 0);
        assert_eq!(t.segments.len(), 2);
    }

    #[test]
    fn overlapping_but_different_speech_is_kept() {
        let mut t = transcript(vec![
            seg(1, 2.0, 5.0, "We should ship the receptionist on Tuesday."),
            seg(0, 3.0, 4.0, "Hold on, let me check the calendar."),
        ]);
        assert_eq!(dedupe_mic_bleed(&mut t, 1.5, 0.6), 0);
    }
}

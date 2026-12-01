use std::{path::Path, time::Duration};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use reqwest::{Client, multipart};
use serde_json::{Value, json};
use vx_core::{
    AudioFormat, CalendarEvent, ChannelLayout, ProviderVendor, SttProvider, SttRequest, Transcript,
    TranscriptSegment, VxError, VxResult,
};

use crate::common;

/// What a meeting says when the transcription service heard no words in it. It is not a provider
/// failure, so the pipeline does not retry it.
pub const NO_SPEECH: &str = "No speech was heard in this recording.";

const DEEPGRAM_LISTEN_URL: &str = "https://api.deepgram.com/v1/listen";
const OPENAI_TRANSCRIPTIONS_URL: &str = "https://api.openai.com/v1/audio/transcriptions";
const GROQ_TRANSCRIPTIONS_URL: &str = "https://api.groq.com/openai/v1/audio/transcriptions";
const ASSEMBLYAI_UPLOAD_URL: &str = "https://api.assemblyai.com/v2/upload";
const ASSEMBLYAI_TRANSCRIPT_URL: &str = "https://api.assemblyai.com/v2/transcript";
const GEMINI_API_ROOT: &str = "https://generativelanguage.googleapis.com/v1beta/models";
const OPENROUTER_CHAT_URL: &str = "https://openrouter.ai/api/v1/chat/completions";

/// Pluggable Speech-to-Text router. The constructor and trait surface remain stable;
/// provider selection is controlled by `ProviderVendor` and model selection by the request.
pub struct SttRouter {
    vendor: ProviderVendor,
    default_model: String,
    client: Client,
    api_key: Option<String>,
}

impl SttRouter {
    pub fn new(vendor: ProviderVendor, default_model: impl Into<String>) -> Self {
        Self {
            vendor,
            default_model: default_model.into(),
            client: common::http_client(),
            api_key: None,
        }
    }

    /// Use this key instead of the saved one (Settings "Test" on a key not yet saved).
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    fn key(&self) -> VxResult<String> {
        match &self.api_key {
            Some(key) => Ok(key.clone()),
            None => common::api_key(self.vendor),
        }
    }

    /// Include calendar title and participant names as provider keyterms when the
    /// caller has matched an invite to this recording.
    pub async fn transcribe_with_calendar(
        &self,
        mut request: SttRequest,
        calendar_event: Option<&CalendarEvent>,
    ) -> VxResult<Transcript> {
        if let Some(event) = calendar_event {
            request.keyterms.extend(keyterms_for_calendar(event));
        }
        self.transcribe(request).await
    }

    async fn transcribe_with_model(
        &self,
        request: SttRequest,
        model: &str,
    ) -> VxResult<Transcript> {
        match self.vendor {
            ProviderVendor::Deepgram => self.transcribe_deepgram(request, model).await,
            ProviderVendor::OpenAi => self.transcribe_openai(request, model).await,
            ProviderVendor::Groq => self.transcribe_groq(request, model).await,
            ProviderVendor::AssemblyAi => self.transcribe_assemblyai(request, model).await,
            ProviderVendor::Gemini => self.transcribe_gemini(request, model).await,
            ProviderVendor::OpenRouter => self.transcribe_openrouter(request, model).await,
            ProviderVendor::LocalWhisper => {
                crate::local_whisper::transcribe(&request, model).await
            }
            _ => Err(VxError::Config(format!(
                "{} does not provide speech transcription",
                self.vendor.as_str()
            ))),
        }
    }

    async fn transcribe_deepgram(&self, request: SttRequest, model: &str) -> VxResult<Transcript> {
        let key = self.key()?;
        let query = deepgram_query(&request, model);
        // Parse the way we asked: a mixed-down stereo file must not be labelled as mic channel 0.
        let layout = if deepgram_multichannel(&request) {
            request.layout
        } else {
            ChannelLayout::MonoExternal
        };
        let upload = self
            .client
            .post(DEEPGRAM_LISTEN_URL)
            .header(reqwest::header::AUTHORIZATION, format!("Token {key}"))
            .query(&query)
            .header(
                reqwest::header::CONTENT_TYPE,
                common::audio_content_type(request.format),
            );
        let response = common::stream_audio(upload, &request.audio_path, self.vendor)
            .await?
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let payload: Value = common::response_json(response, self.vendor).await?;
        // metadata.model_info: {uuid: {name, version, arch}} for each model that ran.
        let answered_by = payload
            .pointer("/metadata/model_info")
            .and_then(Value::as_object)
            .map(|info| {
                info.values()
                    .filter_map(|m| m["name"].as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        tracing::info!(
            vendor = "deepgram",
            requested = model,
            answered_by,
            "speech-to-text answered"
        );
        parse_deepgram_response(payload, self.vendor, model, layout)
    }

    async fn transcribe_openai(&self, request: SttRequest, model: &str) -> VxResult<Transcript> {
        let key = self.key()?;
        let bytes =
            common::read_audio(&request.audio_path, self.vendor, common::MAX_UPLOAD_AUDIO).await?;
        let file = audio_part(&request.audio_path, request.format, bytes)?;
        let response_format = openai_response_format(model);
        let mut form = multipart::Form::new()
            .text("model", model.to_owned())
            .text("response_format", response_format.to_owned())
            .part("file", file);
        if let Some(language) = request.language.as_ref().filter(|s| !s.trim().is_empty()) {
            form = form.text("language", language.trim().to_owned());
        }
        let response = self
            .client
            .post(OPENAI_TRANSCRIPTIONS_URL)
            .bearer_auth(key)
            .multipart(form)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let payload: Value = common::response_json(response, self.vendor).await?;
        parse_openai_transcription(payload, self.vendor, model)
    }

    async fn transcribe_groq(&self, request: SttRequest, model: &str) -> VxResult<Transcript> {
        let key = self.key()?;
        let bytes =
            common::read_audio(&request.audio_path, self.vendor, common::MAX_UPLOAD_AUDIO).await?;
        let file = audio_part(&request.audio_path, request.format, bytes)?;
        let mut form = multipart::Form::new()
            .text("model", model.to_owned())
            .text("response_format", "verbose_json".to_owned())
            .part("file", file);
        if let Some(language) = request.language.as_ref().filter(|s| !s.trim().is_empty()) {
            form = form.text("language", language.trim().to_owned());
        }
        let response = self
            .client
            .post(GROQ_TRANSCRIPTIONS_URL)
            .bearer_auth(key)
            .multipart(form)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let payload: Value = common::response_json(response, self.vendor).await?;
        parse_openai_transcription(payload, self.vendor, model)
    }

    async fn transcribe_assemblyai(
        &self,
        request: SttRequest,
        model: &str,
    ) -> VxResult<Transcript> {
        let key = self.key()?;
        let upload = self
            .client
            .post(ASSEMBLYAI_UPLOAD_URL)
            .header("authorization", &key)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream");
        let upload = common::stream_audio(upload, &request.audio_path, self.vendor)
            .await?
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let upload_value: Value = common::response_json(upload, self.vendor).await?;
        let audio_url = required_string(&upload_value, "upload_url", self.vendor, "upload URL")?;

        let stereo = request.layout == ChannelLayout::StereoMicLeftMonitorRight;
        let body = assemblyai_request_body(&request, model, audio_url);
        let create = self
            .client
            .post(ASSEMBLYAI_TRANSCRIPT_URL)
            .header("authorization", &key)
            .json(&body)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let mut transcript: Value = common::response_json(create, self.vendor).await?;
        let id = required_string(&transcript, "id", self.vendor, "transcript ID")?.to_owned();

        for attempt in 0..180 {
            match transcript.get("status").and_then(Value::as_str) {
                Some("completed") => {
                    return parse_assemblyai_response(transcript, self.vendor, model, stereo);
                }
                Some("error") => {
                    return Err(VxError::Provider {
                        provider: self.vendor.as_str().to_owned(),
                        detail: "AssemblyAI transcription failed".to_owned(),
                    });
                }
                Some("queued") | Some("processing") => {}
                _ => {
                    return Err(VxError::Provider {
                        provider: self.vendor.as_str().to_owned(),
                        detail: "AssemblyAI returned an unknown transcription status".to_owned(),
                    });
                }
            }
            if attempt == 179 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            let response = self
                .client
                .get(format!("{ASSEMBLYAI_TRANSCRIPT_URL}/{id}"))
                .header("authorization", &key)
                .send()
                .await
                .map_err(|_| common::safe_request_error(self.vendor))?;
            transcript = common::response_json(response, self.vendor).await?;
        }
        Err(VxError::Provider {
            provider: self.vendor.as_str().to_owned(),
            detail: "AssemblyAI transcription timed out".to_owned(),
        })
    }

    async fn transcribe_gemini(&self, request: SttRequest, model: &str) -> VxResult<Transcript> {
        let key = self.key()?;
        let bytes =
            common::read_audio(&request.audio_path, self.vendor, common::MAX_INLINE_AUDIO).await?;
        let mut prompt = String::from(
            "Transcribe all speech in this recording. Return only a JSON object with fields language, duration_sec, full_text, and segments. Each segment must have start_sec, end_sec, speaker_id, optional channel, text, and optional confidence. Preserve speaker changes and use readable stable speaker labels. Do not invent words or speaker names.",
        );
        if let Some(language) = request.language.as_ref().filter(|s| !s.trim().is_empty()) {
            prompt.push_str(&format!(" The expected language is {}.", language.trim()));
        }
        let body = gemini_stt_request_body(&request, prompt, &bytes);
        let url = format!("{GEMINI_API_ROOT}/{}:generateContent", url_component(model));
        // The key travels in a header, never in the URL, so the URL is safe to log.
        tracing::info!(vendor = "gemini", model, %url, "sending speech-to-text request");
        let response = self
            .client
            .post(url)
            .header("x-goog-api-key", key)
            .json(&body)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let payload: Value = common::response_json(response, self.vendor).await?;
        let answered_by = payload["modelVersion"].as_str().unwrap_or("");
        tracing::info!(vendor = "gemini", answered_by, "speech-to-text answered");
        let text = gemini_text(&payload).ok_or_else(|| VxError::Provider {
            provider: self.vendor.as_str().to_owned(),
            detail: "Gemini returned no transcription content".to_owned(),
        })?;
        let transcript = common::parse_json_content(text)?;
        parse_structured_transcript(transcript, self.vendor, model)
    }

    async fn transcribe_openrouter(
        &self,
        request: SttRequest,
        model: &str,
    ) -> VxResult<Transcript> {
        let key = self.key()?;
        let bytes =
            common::read_audio(&request.audio_path, self.vendor, common::MAX_INLINE_AUDIO).await?;
        let mut prompt = String::from(
            "Transcribe the attached audio. Return only JSON with language, duration_sec, full_text, and segments. Each segment needs start_sec, end_sec, speaker_id, optional channel, text, and optional confidence. Attribute speakers only when supported by the audio.",
        );
        if let Some(language) = request.language.as_ref().filter(|s| !s.trim().is_empty()) {
            prompt.push_str(&format!(" The expected language is {}.", language.trim()));
        }
        let body = openrouter_stt_request_body(&request, model, prompt, &bytes);
        let response = self
            .client
            .post(OPENROUTER_CHAT_URL)
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let payload: Value = common::response_json(response, self.vendor).await?;
        let answered_by = payload["model"].as_str().unwrap_or("");
        tracing::info!(
            vendor = "openrouter",
            requested = model,
            answered_by,
            "speech-to-text answered"
        );
        let content = payload
            .pointer("/choices/0/message/content")
            .and_then(content_text)
            .ok_or_else(|| VxError::Provider {
                provider: self.vendor.as_str().to_owned(),
                detail: "OpenRouter returned no transcription content".to_owned(),
            })?;
        let transcript = common::parse_json_content(content)?;
        parse_structured_transcript(transcript, self.vendor, model)
    }
}

pub fn keyterms_for_calendar(event: &CalendarEvent) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let candidates = std::iter::once(event.title.as_str())
        .chain(event.organizer_name.as_deref())
        .chain(
            event
                .attendees
                .iter()
                .filter_map(|attendee| attendee.display_name.as_deref()),
        );
    candidates
        .filter_map(|candidate| {
            let term = candidate.trim();
            if term.is_empty() || !seen.insert(term.to_lowercase()) {
                None
            } else {
                Some(term.to_owned())
            }
        })
        .collect()
}

#[async_trait]
impl SttProvider for SttRouter {
    fn vendor(&self) -> ProviderVendor {
        self.vendor
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    async fn transcribe(&self, request: SttRequest) -> VxResult<Transcript> {
        let model = request
            .model_id
            .clone()
            .unwrap_or_else(|| self.default_model.clone())
            .trim()
            .to_owned();
        if model.is_empty() {
            return Err(VxError::Config("STT model cannot be empty".to_owned()));
        }
        tracing::info!(vendor = self.vendor.as_str(), model = %model, "transcribing");
        self.transcribe_with_model(request, &model).await
    }
}

/// Build the canonical Deepgram query. `reqwest` encodes each keyterm as a separate
/// query parameter, so titles and names containing punctuation cannot alter the URL.
/// Per-channel transcription only makes sense for the stereo (mic L, monitor R) capture.
fn deepgram_multichannel(request: &SttRequest) -> bool {
    request.enable_multichannel && request.layout == ChannelLayout::StereoMicLeftMonitorRight
}

pub fn deepgram_query(request: &SttRequest, model: &str) -> Vec<(String, String)> {
    let stereo = deepgram_multichannel(request);
    let mut query = vec![
        ("model".to_owned(), model.to_owned()),
        ("multichannel".to_owned(), stereo.to_string()),
        ("diarize".to_owned(), request.enable_diarization.to_string()),
        ("smart_format".to_owned(), "true".to_owned()),
        ("punctuate".to_owned(), "true".to_owned()),
        ("redact_usage".to_owned(), "true".to_owned()),
        // Utterances split at pauses and at every diarized speaker change, on one channel or two,
        // so each becomes one transcript segment with one speaker.
        ("paragraphs".to_owned(), "true".to_owned()),
        ("utterances".to_owned(), "true".to_owned()),
    ];
    if let Some(language) = request.language.as_ref().filter(|s| !s.trim().is_empty()) {
        query.push(("language".to_owned(), language.trim().to_owned()));
    }
    // Deepgram Nova-3 limits keyterm prompting to 500 tokens. A conservative
    // character budget and term cap keeps names and invite titles below that limit.
    let mut chars_left = 250usize;
    let mut seen = std::collections::HashSet::new();
    for term in request.keyterms.iter().map(|s| s.trim()) {
        if term.is_empty()
            || !seen.insert(term.to_lowercase())
            || query.len() >= 25
            || chars_left == 0
        {
            continue;
        }
        let clean: String = term.chars().filter(|c| !c.is_control()).take(80).collect();
        if clean.is_empty() {
            continue;
        }
        let truncated: String = clean.chars().take(chars_left).collect();
        if truncated.is_empty() {
            break;
        }
        chars_left = chars_left.saturating_sub(truncated.len());
        query.push(("keyterm".to_owned(), truncated));
    }
    query
}

fn audio_part(path: &Path, format: AudioFormat, bytes: Vec<u8>) -> VxResult<multipart::Part> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("recording.{}", format.extension()));
    multipart::Part::bytes(bytes)
        .file_name(name)
        .mime_str(format.mime_type())
        .map_err(|_| VxError::Config("unsupported audio MIME type".to_owned()))
}

fn openai_response_format(model: &str) -> &'static str {
    if model.to_ascii_lowercase().contains("whisper") {
        "verbose_json"
    } else {
        "json"
    }
}

fn assemblyai_request_body(request: &SttRequest, model: &str, audio_url: &str) -> Value {
    let mut body = json!({
        "audio_url": audio_url,
        "speech_models": [model],
        "speaker_labels": true,
        "multichannel": request.layout == ChannelLayout::StereoMicLeftMonitorRight,
        "format_text": true,
    });
    if let Some(language) = request.language.as_ref().filter(|s| !s.trim().is_empty()) {
        body["language_code"] = json!(language.trim());
    }
    body
}

fn gemini_stt_request_body(request: &SttRequest, prompt: String, bytes: &[u8]) -> Value {
    json!({
        "contents": [{ "role": "user", "parts": [
            {"text": prompt},
            {"inline_data": {"mime_type": request.format.mime_type(), "data": STANDARD.encode(bytes)}}
        ]}],
        "generationConfig": {"responseMimeType": "application/json", "temperature": 0}
    })
}

fn openrouter_stt_request_body(
    request: &SttRequest,
    model: &str,
    prompt: String,
    bytes: &[u8],
) -> Value {
    let audio_format = match request.format {
        AudioFormat::Flac => "flac",
        AudioFormat::Wav => "wav",
        AudioFormat::OggOpus => "ogg",
        AudioFormat::M4a => "m4a",
        AudioFormat::WebM => "webm",
    };
    json!({
        "model": model,
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": prompt},
            {"type": "input_audio", "input_audio": {"data": STANDARD.encode(bytes), "format": audio_format}}
        ]}],
        "temperature": 0,
        "response_format": {"type": "json_object"}
    })
}

fn parse_deepgram_response(
    value: Value,
    vendor: ProviderVendor,
    model: &str,
    layout: ChannelLayout,
) -> VxResult<Transcript> {
    let results = value.get("results").unwrap_or(&Value::Null);
    let mut segments = Vec::new();
    if let Some(utterances) = results.get("utterances").and_then(Value::as_array) {
        for utterance in utterances {
            let text = string_at(utterance, "transcript")
                .unwrap_or_default()
                .trim()
                .to_owned();
            if text.is_empty() {
                continue;
            }
            let channel = (layout == ChannelLayout::StereoMicLeftMonitorRight)
                .then(|| {
                    number_at(utterance, "channel_index")
                        .or_else(|| number_at(utterance, "channel"))
                })
                .flatten()
                .map(|n| n as u8);
            // An utterance ends at a pause, not always at a change of speaker: when one person
            // answers another within a fraction of a second, both are in one utterance and its
            // `speaker` is only the first one. Split it wherever its words change speaker.
            let runs = utterance
                .get("words")
                .and_then(Value::as_array)
                .map(|words| speaker_runs(words))
                .unwrap_or_default();
            if runs.len() > 1 {
                for run in runs {
                    segments.push(TranscriptSegment {
                        index: segments.len(),
                        start_sec: run.start,
                        end_sec: run.end,
                        channel,
                        speaker_id: deepgram_speaker_id(channel, run.speaker),
                        speaker_name: None,
                        text: run.text,
                        confidence: run.confidence,
                    });
                }
                continue;
            }
            let speaker = number_at(utterance, "speaker");
            segments.push(TranscriptSegment {
                index: segments.len(),
                start_sec: number_at(utterance, "start").unwrap_or(0.0),
                end_sec: number_at(utterance, "end").unwrap_or(0.0),
                channel,
                speaker_id: deepgram_speaker_id(channel, speaker),
                speaker_name: None,
                text,
                confidence: number_at(utterance, "confidence").map(|n| n as f32),
            });
        }
    }
    if segments.is_empty() {
        segments = deepgram_word_segments(results, layout);
    }
    if segments.is_empty()
        && let Some(channels) = results.get("channels").and_then(Value::as_array)
    {
        for (channel_idx, channel) in channels.iter().enumerate() {
            let Some(alt) = channel.pointer("/alternatives/0") else {
                continue;
            };
            let text = string_at(alt, "transcript")
                .unwrap_or_default()
                .trim()
                .to_owned();
            if text.is_empty() {
                continue;
            }
            segments.push(TranscriptSegment {
                index: segments.len(),
                start_sec: 0.0,
                end_sec: number_at(&value, "metadata.duration").unwrap_or(0.0),
                channel: (layout == ChannelLayout::StereoMicLeftMonitorRight)
                    .then_some(channel_idx as u8),
                speaker_id: if layout == ChannelLayout::StereoMicLeftMonitorRight {
                    format!("Channel {channel_idx}")
                } else {
                    "Speaker 0".to_owned()
                },
                speaker_name: None,
                text,
                confidence: number_at(alt, "confidence").map(|n| n as f32),
            });
        }
    }
    if segments.is_empty() {
        // Deepgram answered and heard no words: retrying the same audio cannot change that.
        return Err(VxError::Refused(NO_SPEECH.to_owned()));
    }
    let full_text = segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let language = results
        .pointer("/channels/0/detected_language")
        .and_then(Value::as_str)
        .or_else(|| {
            results
                .pointer("/channels/0/language")
                .and_then(Value::as_str)
        })
        .map(str::to_owned);
    Ok(Transcript {
        provider: vendor,
        model_id: model.to_owned(),
        language,
        duration_sec: number_at(&value, "metadata.duration")
            .or_else(|| segments.last().map(|s| s.end_sec))
            .unwrap_or(0.0),
        segments,
        full_text,
        created_at: Utc::now(),
    })
}

/// Consecutive words by one speaker.
struct SpeakerRun {
    speaker: Option<f64>,
    start: f64,
    end: f64,
    text: String,
    confidence: Option<f32>,
}

fn speaker_runs(words: &[Value]) -> Vec<SpeakerRun> {
    let mut runs: Vec<SpeakerRun> = Vec::new();
    let mut confidences: Vec<Vec<f32>> = Vec::new();
    for word in words {
        let text = string_at(word, "punctuated_word")
            .or_else(|| string_at(word, "word"))
            .unwrap_or_default();
        if text.is_empty() {
            continue;
        }
        let speaker = number_at(word, "speaker");
        let start = number_at(word, "start").unwrap_or(0.0);
        let end = number_at(word, "end").unwrap_or(start);
        match runs.last_mut() {
            Some(last) if last.speaker == speaker => {
                last.text.push(' ');
                last.text.push_str(text);
                last.end = end;
            }
            _ => {
                runs.push(SpeakerRun {
                    speaker,
                    start,
                    end,
                    text: text.to_owned(),
                    confidence: None,
                });
                confidences.push(Vec::new());
            }
        }
        if let (Some(c), Some(list)) = (number_at(word, "confidence"), confidences.last_mut()) {
            list.push(c as f32);
        }
    }
    for (run, list) in runs.iter_mut().zip(confidences) {
        if !list.is_empty() {
            run.confidence = Some(list.iter().sum::<f32>() / list.len() as f32);
        }
    }
    runs
}

/// With multichannel + diarize Deepgram numbers speakers per channel from 0, so in stereo the
/// channel decides: the mic (0) is the host, remote voices are told apart within channel 1.
fn deepgram_speaker_id(channel: Option<u8>, speaker: Option<f64>) -> String {
    match (channel, speaker) {
        (Some(0), _) => "Channel 0".to_owned(),
        (Some(c), Some(n)) => format!("Channel {c} Speaker {n}"),
        (Some(c), None) => format!("Channel {c}"),
        (None, Some(n)) => format!("Speaker {n}"),
        (None, None) => "Speaker 0".to_owned(),
    }
}

fn deepgram_word_segments(results: &Value, layout: ChannelLayout) -> Vec<TranscriptSegment> {
    let Some(channels) = results.get("channels").and_then(Value::as_array) else {
        return vec![];
    };
    let mut segments: Vec<TranscriptSegment> = Vec::new();
    for (channel_idx, channel) in channels.iter().enumerate() {
        let Some(words) = channel
            .pointer("/alternatives/0/words")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for word in words {
            let text = string_at(word, "punctuated_word")
                .or_else(|| string_at(word, "word"))
                .unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            let speaker = number_at(word, "speaker");
            let channel_no =
                (layout == ChannelLayout::StereoMicLeftMonitorRight).then_some(channel_idx as u8);
            let speaker_id = deepgram_speaker_id(channel_no, speaker);
            let start = number_at(word, "start").unwrap_or(0.0);
            let end = number_at(word, "end").unwrap_or(start);
            let can_append = segments.last().is_some_and(|last| {
                last.speaker_id == speaker_id
                    && last.channel == channel_no
                    && start - last.end_sec <= 1.2
            });
            if can_append {
                let last = segments.last_mut().expect("checked last segment");
                last.text.push(' ');
                last.text.push_str(text);
                last.end_sec = end;
                if let Some(confidence) = number_at(word, "confidence") {
                    last.confidence = Some(
                        last.confidence
                            .map(|old| (old + confidence as f32) / 2.0)
                            .unwrap_or(confidence as f32),
                    );
                }
            } else {
                segments.push(TranscriptSegment {
                    index: segments.len(),
                    start_sec: start,
                    end_sec: end,
                    channel: channel_no,
                    speaker_id,
                    speaker_name: None,
                    text: text.to_owned(),
                    confidence: number_at(word, "confidence").map(|n| n as f32),
                });
            }
        }
    }
    segments
}

fn parse_openai_transcription(
    value: Value,
    vendor: ProviderVendor,
    model: &str,
) -> VxResult<Transcript> {
    let text = string_at(&value, "text")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let mut segments = Vec::new();
    if let Some(raw_segments) = value.get("segments").and_then(Value::as_array) {
        for segment in raw_segments {
            let segment_text = string_at(segment, "text")
                .unwrap_or_default()
                .trim()
                .to_owned();
            if segment_text.is_empty() {
                continue;
            }
            let speaker = string_at(segment, "speaker_id")
                .or_else(|| string_at(segment, "speaker"))
                .map(str::to_owned);
            segments.push(TranscriptSegment {
                index: segments.len(),
                start_sec: number_at(segment, "start").unwrap_or(0.0),
                end_sec: number_at(segment, "end").unwrap_or(0.0),
                channel: number_at(segment, "channel").map(|n| n as u8),
                speaker_id: speaker.unwrap_or_else(|| "Speaker 0".to_owned()),
                speaker_name: None,
                text: segment_text,
                confidence: number_at(segment, "confidence").map(|n| n as f32),
            });
        }
    }
    if segments.is_empty() && !text.is_empty() {
        segments.push(TranscriptSegment {
            index: 0,
            start_sec: 0.0,
            end_sec: number_at(&value, "duration").unwrap_or(0.0),
            channel: None,
            speaker_id: "Speaker 0".to_owned(),
            speaker_name: None,
            text: text.clone(),
            confidence: None,
        });
    }
    if segments.is_empty() {
        return Err(VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "transcription response contained no text".to_owned(),
        });
    }
    let full_text = if text.is_empty() {
        segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        text
    };
    Ok(Transcript {
        provider: vendor,
        model_id: model.to_owned(),
        language: string_at(&value, "language").map(str::to_owned),
        duration_sec: number_at(&value, "duration")
            .or_else(|| segments.last().map(|s| s.end_sec))
            .unwrap_or(0.0),
        segments,
        full_text,
        created_at: Utc::now(),
    })
}

fn parse_assemblyai_response(
    value: Value,
    vendor: ProviderVendor,
    model: &str,
    stereo: bool,
) -> VxResult<Transcript> {
    let mut segments = Vec::new();
    if let Some(utterances) = value.get("utterances").and_then(Value::as_array) {
        for utterance in utterances {
            let text = string_at(utterance, "text")
                .unwrap_or_default()
                .trim()
                .to_owned();
            if text.is_empty() {
                continue;
            }
            let start_ms = number_at(utterance, "start").unwrap_or(0.0);
            let end_ms = number_at(utterance, "end").unwrap_or(start_ms);
            let speaker = string_at(utterance, "speaker").unwrap_or("A");
            let channel = number_at(utterance, "channel")
                .map(|n| (n as u8).saturating_sub(1))
                .or_else(|| number_at(utterance, "channel_index").map(|n| n as u8));
            segments.push(TranscriptSegment {
                index: segments.len(),
                start_sec: start_ms / 1000.0,
                end_sec: end_ms / 1000.0,
                channel,
                speaker_id: format!("Speaker {speaker}"),
                speaker_name: None,
                text,
                confidence: number_at(utterance, "confidence").map(|n| n as f32),
            });
        }
    }
    if segments.is_empty()
        && let Some(words) = value.get("words").and_then(Value::as_array)
    {
        for word in words {
            let text = string_at(word, "text").unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            let start = number_at(word, "start").unwrap_or(0.0);
            let end = number_at(word, "end").unwrap_or(start);
            let speaker = string_at(word, "speaker").unwrap_or("A");
            segments.push(TranscriptSegment {
                index: segments.len(),
                start_sec: start / 1000.0,
                end_sec: end / 1000.0,
                channel: stereo.then_some(0),
                speaker_id: format!("Speaker {speaker}"),
                speaker_name: None,
                text: text.to_owned(),
                confidence: number_at(word, "confidence").map(|n| n as f32),
            });
        }
    }
    if segments.is_empty() {
        let text = string_at(&value, "text")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !text.is_empty() {
            segments.push(TranscriptSegment {
                index: 0,
                start_sec: 0.0,
                end_sec: number_at(&value, "audio_duration").unwrap_or(0.0),
                channel: None,
                speaker_id: "Speaker A".to_owned(),
                speaker_name: None,
                text,
                confidence: None,
            });
        }
    }
    if segments.is_empty() {
        return Err(VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "AssemblyAI response contained no transcript".to_owned(),
        });
    }
    let full_text = string_at(&value, "text")
        .map(str::to_owned)
        .unwrap_or_else(|| {
            segments
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        });
    Ok(Transcript {
        provider: vendor,
        model_id: model.to_owned(),
        language: string_at(&value, "language_code").map(str::to_owned),
        duration_sec: number_at(&value, "audio_duration")
            .or_else(|| segments.last().map(|s| s.end_sec))
            .unwrap_or(0.0),
        segments,
        full_text,
        created_at: Utc::now(),
    })
}

fn parse_structured_transcript(
    value: Value,
    vendor: ProviderVendor,
    model: &str,
) -> VxResult<Transcript> {
    let raw_segments = value
        .get("segments")
        .and_then(Value::as_array)
        .ok_or_else(|| VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "transcription JSON is missing segments".to_owned(),
        })?;
    let mut segments = Vec::new();
    for segment in raw_segments {
        let text = string_at(segment, "text")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if text.is_empty() {
            continue;
        }
        segments.push(TranscriptSegment {
            index: segments.len(),
            start_sec: number_at(segment, "start_sec")
                .or_else(|| number_at(segment, "start"))
                .ok_or_else(|| {
                    VxError::InvalidInput("transcription segment is missing start time".to_owned())
                })?,
            end_sec: number_at(segment, "end_sec")
                .or_else(|| number_at(segment, "end"))
                .ok_or_else(|| {
                    VxError::InvalidInput("transcription segment is missing end time".to_owned())
                })?,
            channel: number_at(segment, "channel").map(|n| n as u8),
            speaker_id: string_at(segment, "speaker_id")
                .or_else(|| string_at(segment, "speaker"))
                .unwrap_or("Speaker 0")
                .to_owned(),
            speaker_name: None,
            text,
            confidence: number_at(segment, "confidence").map(|n| n as f32),
        });
    }
    if segments.is_empty() {
        return Err(VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "transcription JSON contained no spoken segments".to_owned(),
        });
    }
    let full_text = string_at(&value, "full_text")
        .or_else(|| string_at(&value, "transcript"))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            segments
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        });
    Ok(Transcript {
        provider: vendor,
        model_id: model.to_owned(),
        language: string_at(&value, "language").map(str::to_owned),
        duration_sec: number_at(&value, "duration_sec")
            .or_else(|| segments.last().map(|s| s.end_sec))
            .unwrap_or(0.0),
        segments,
        full_text,
        created_at: Utc::now(),
    })
}

fn required_string<'a>(
    value: &'a Value,
    field: &str,
    vendor: ProviderVendor,
    label: &str,
) -> VxResult<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: format!("provider response is missing {label}"),
        })
}

fn gemini_text(value: &Value) -> Option<&str> {
    value
        .pointer("/candidates/0/content/parts")?
        .as_array()?
        .iter()
        .find_map(|p| p.get("text").and_then(Value::as_str))
}

fn content_text(value: &Value) -> Option<&str> {
    match value {
        Value::String(s) => Some(s),
        Value::Array(parts) => parts
            .iter()
            .find_map(|p| p.get("text").and_then(Value::as_str)),
        _ => None,
    }
}

fn string_at<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    field
        .split('.')
        .try_fold(value, |v, part| v.get(part))?
        .as_str()
}

fn number_at(value: &Value, field: &str) -> Option<f64> {
    field
        .split('.')
        .try_fold(value, |v, part| v.get(part))?
        .as_f64()
        .or_else(|| {
            field
                .split('.')
                .try_fold(value, |v, part| v.get(part))?
                .as_i64()
                .map(|n| n as f64)
        })
}

fn url_component(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(layout: ChannelLayout) -> SttRequest {
        SttRequest {
            audio_path: "/tmp/recording.wav".into(),
            format: AudioFormat::Wav,
            layout,
            model_id: None,
            language: Some("en-US".into()),
            // What the pipeline sends: diarize always, multichannel for the stereo capture.
            enable_diarization: true,
            enable_multichannel: layout == ChannelLayout::StereoMicLeftMonitorRight,
            keyterms: vec![
                "Acme Roofing".into(),
                "Sarah & Alex".into(),
                "acme roofing".into(),
            ],
        }
    }

    #[test]
    fn deepgram_query_enables_stereo_features_and_encodes_keyterms() {
        let query = deepgram_query(&request(ChannelLayout::StereoMicLeftMonitorRight), "nova-3");
        let find = |name: &str| {
            query
                .iter()
                .filter(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(find("multichannel"), ["true"]);
        assert_eq!(find("diarize"), ["true"]);
        assert_eq!(find("smart_format"), ["true"]);
        assert_eq!(find("paragraphs"), ["true"]);
        assert_eq!(find("utterances"), ["true"]);
        assert_eq!(find("keyterm"), ["Acme Roofing", "Sarah & Alex"]);
        let encoded = reqwest::Url::parse_with_params(DEEPGRAM_LISTEN_URL, &query).unwrap();
        let pairs = encoded.query_pairs().collect::<Vec<_>>();
        assert!(
            pairs
                .iter()
                .any(|(k, v)| k == "keyterm" && v == "Sarah & Alex")
        );
    }

    #[test]
    fn deepgram_query_honours_request_flags() {
        let mut req = request(ChannelLayout::StereoMicLeftMonitorRight);
        req.enable_diarization = false;
        req.enable_multichannel = false;
        let query = deepgram_query(&req, "nova-3");
        assert!(query.contains(&("diarize".to_owned(), "false".to_owned())));
        assert!(query.contains(&("multichannel".to_owned(), "false".to_owned())));
        // Multichannel on a mono file is meaningless; the layout still gates it.
        let mut mono = request(ChannelLayout::MonoExternal);
        mono.enable_multichannel = true;
        let query = deepgram_query(&mono, "nova-3");
        assert!(query.contains(&("multichannel".to_owned(), "false".to_owned())));
    }

    #[test]
    fn deepgram_mono_disables_multichannel_but_keeps_diarization_and_utterances() {
        let query = deepgram_query(&request(ChannelLayout::MonoExternal), "nova-3");
        assert!(query.contains(&("multichannel".to_owned(), "false".to_owned())));
        assert!(query.contains(&("diarize".to_owned(), "true".to_owned())));
        for key in ["paragraphs", "utterances", "smart_format", "punctuate"] {
            assert!(
                query.contains(&(key.to_owned(), "true".to_owned())),
                "{key}"
            );
        }
    }

    #[test]
    fn an_utterance_holding_two_speakers_is_split_where_the_speaker_changes() {
        // What Deepgram returned for a quick answer (0.2 s gap): one utterance, speaker 0, whose
        // words belong to speakers 0 then 1.
        let w = |t: &str, s: f64, e: f64, sp: u32| json!({"word": t.to_lowercase(), "punctuated_word": t, "start": s, "end": e, "speaker": sp, "confidence": 0.9});
        let payload = json!({"metadata": {"duration": 6.0}, "results": {"channels": [{}], "utterances": [
            {"start": 0.0, "end": 4.0, "speaker": 0, "channel": 0, "confidence": 0.9, "transcript": "Can you send it? Yes, tonight.",
             "words": [w("Can", 0.0, 0.3, 0), w("you", 0.3, 0.5, 0), w("send", 0.5, 0.8, 0), w("it?", 0.8, 1.1, 0),
                       w("Yes,", 1.3, 1.6, 1), w("tonight.", 1.6, 2.2, 1)]},
            {"start": 4.5, "end": 5.5, "speaker": 0, "channel": 0, "confidence": 0.9, "transcript": "Great.",
             "words": [w("Great.", 4.5, 5.5, 0)]}
        ]}});
        let t = parse_deepgram_response(payload, ProviderVendor::Deepgram, "nova-3", ChannelLayout::MonoExternal).unwrap();
        let got: Vec<_> = t.segments.iter().map(|s| (s.speaker_id.as_str(), s.text.as_str(), s.start_sec)).collect();
        assert_eq!(got, [("Speaker 0", "Can you send it?", 0.0), ("Speaker 1", "Yes, tonight.", 1.3), ("Speaker 0", "Great.", 4.5)]);
        assert_eq!(t.segments.iter().map(|s| s.index).collect::<Vec<_>>(), [0, 1, 2]);
    }

    #[test]
    fn parses_deepgram_stereo_utterances_and_language() {
        let value = json!({
            "metadata": {"duration": 3.2},
            "results": {
                "channels": [{"detected_language": "en-US", "alternatives": [{"transcript": "Hello there."}]}],
                "utterances": [
                    {"start": 0.1, "end": 1.2, "channel_index": 0, "speaker": 0, "confidence": 0.97, "transcript": "Hello."},
                    {"start": 1.4, "end": 2.4, "channel_index": 1, "speaker": 1, "confidence": 0.92, "transcript": "Hi, Alex."}
                ]
            }
        });
        let t = parse_deepgram_response(
            value,
            ProviderVendor::Deepgram,
            "nova-3",
            ChannelLayout::StereoMicLeftMonitorRight,
        )
        .unwrap();
        assert_eq!(t.language.as_deref(), Some("en-US"));
        assert_eq!(t.duration_sec, 3.2);
        assert_eq!(t.segments.len(), 2);
        assert_eq!(t.segments[0].speaker_id, "Channel 0");
        assert_eq!(t.segments[1].speaker_id, "Channel 1 Speaker 1");
        assert_eq!(t.segments[1].channel, Some(1));
        assert_eq!(t.segments[1].text, "Hi, Alex.");
    }

    #[test]
    fn stereo_speakers_stay_apart_when_deepgram_numbers_each_channel_from_zero() {
        // Multichannel + diarize: Deepgram restarts speaker numbering per channel.
        let utterances = json!({"results": {"channels": [{}, {}], "utterances": [
            {"start": 0.1, "end": 1.0, "channel": 0, "speaker": 0, "transcript": "Morning, team."},
            {"start": 1.2, "end": 2.0, "channel": 1, "speaker": 0, "transcript": "Hi Alex."},
            {"start": 2.2, "end": 3.0, "channel": 1, "speaker": 1, "transcript": "Hello from me too."}
        ]}});
        let words = json!({"results": {"channels": [
            {"alternatives": [{"transcript": "Morning", "words": [{"word": "morning", "start": 0.1, "end": 0.5, "speaker": 0}]}]},
            {"alternatives": [{"transcript": "Hi", "words": [{"word": "hi", "start": 1.2, "end": 1.5, "speaker": 0}]}]}
        ]}});
        for payload in [utterances, words] {
            let t = parse_deepgram_response(
                payload,
                ProviderVendor::Deepgram,
                "nova-3",
                ChannelLayout::StereoMicLeftMonitorRight,
            )
            .unwrap();
            let ids: Vec<_> = t.segments.iter().map(|s| s.speaker_id.as_str()).collect();
            assert_eq!(ids[0], "Channel 0", "the mic channel is the host: {ids:?}");
            assert_ne!(
                ids[0], ids[1],
                "mic and remote must not share a label: {ids:?}"
            );
            if let Some(third) = ids.get(2) {
                assert_ne!(ids[1], *third, "remote speakers stay distinct: {ids:?}");
            }
        }
    }

    #[test]
    fn parses_openai_and_groq_verbose_json_segments() {
        let value = json!({"text":"Good morning.","language":"en","duration":1.4,"segments":[{"start":0.2,"end":1.1,"text":"Good morning.","speaker_id":"Speaker 2"}]});
        let t = parse_openai_transcription(value, ProviderVendor::Groq, "whisper-large-v3-turbo")
            .unwrap();
        assert_eq!(t.segments[0].start_sec, 0.2);
        assert_eq!(t.segments[0].speaker_id, "Speaker 2");
        assert_eq!(t.language.as_deref(), Some("en"));
    }

    #[test]
    fn a_deepgram_answer_with_no_words_says_no_speech_was_heard_and_is_not_a_provider_failure() {
        let empty = json!({"metadata":{"duration":26.2},"results":{"channels":[
            {"alternatives":[{"transcript":"","confidence":0.0,"words":[]}]},
            {"alternatives":[{"transcript":"","confidence":0.0,"words":[]}]}]}});
        let err = parse_deepgram_response(
            empty,
            ProviderVendor::Deepgram,
            "nova-3",
            ChannelLayout::StereoMicLeftMonitorRight,
        )
        .unwrap_err();
        assert!(
            matches!(&err, VxError::Refused(m) if m == NO_SPEECH),
            "{err:?}"
        );
        assert_eq!(err.to_string(), "No speech was heard in this recording.");
    }

    #[test]
    fn parses_assemblyai_milliseconds_and_structured_json_audio_transcripts() {
        let aa = json!({"status":"completed","text":"Hello.","audio_duration":1.0,"utterances":[{"start":100,"end":800,"speaker":"A","channel":2,"text":"Hello."}]});
        let t = parse_assemblyai_response(aa, ProviderVendor::AssemblyAi, "universal-2", false)
            .unwrap();
        assert_eq!(t.segments[0].start_sec, 0.1);
        assert_eq!(t.segments[0].speaker_id, "Speaker A");
        assert_eq!(t.segments[0].channel, Some(1));
        let structured = json!({"language":"en","duration_sec":1.0,"full_text":"Hello.","segments":[{"start_sec":0.0,"end_sec":1.0,"speaker_id":"Speaker 0","text":"Hello."}]});
        let t = parse_structured_transcript(structured, ProviderVendor::Gemini, "gemini-2.5-flash")
            .unwrap();
        assert_eq!(t.full_text, "Hello.");
    }

    #[test]
    fn openai_assemblyai_gemini_and_openrouter_build_expected_stt_requests() {
        let stereo = request(ChannelLayout::StereoMicLeftMonitorRight);
        assert_eq!(openai_response_format("whisper-1"), "verbose_json");
        assert_eq!(openai_response_format("gpt-4o-transcribe"), "json");
        let assembly =
            assemblyai_request_body(&stereo, "universal-2", "https://upload.example/audio");
        assert_eq!(assembly["speaker_labels"], true);
        assert_eq!(assembly["multichannel"], true);
        assert_eq!(assembly["speech_models"][0], "universal-2");
        assert_eq!(assembly["language_code"], "en-US");
        let gemini = gemini_stt_request_body(&stereo, "Transcribe this".into(), b"audio");
        assert_eq!(
            gemini["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(
            gemini["contents"][0]["parts"][1]["inline_data"]["data"],
            STANDARD.encode(b"audio")
        );
        let openrouter = openrouter_stt_request_body(
            &stereo,
            "google/gemini-audio",
            "Transcribe this".into(),
            b"audio",
        );
        assert_eq!(openrouter["model"], "google/gemini-audio");
        assert_eq!(
            openrouter["messages"][0]["content"][1]["type"],
            "input_audio"
        );
        assert_eq!(
            openrouter["messages"][0]["content"][1]["input_audio"]["format"],
            "wav"
        );
    }

    #[test]
    fn rejects_malformed_provider_payloads_and_bounds_keyterms() {
        assert!(
            parse_openai_transcription(json!({"text":""}), ProviderVendor::OpenAi, "whisper-1")
                .is_err()
        );
        let mut req = request(ChannelLayout::MonoSpeakerphone);
        req.keyterms = vec!["x".repeat(2000)];
        let terms = deepgram_query(&req, "nova-3")
            .into_iter()
            .filter(|(k, _)| k == "keyterm")
            .collect::<Vec<_>>();
        assert_eq!(terms.len(), 1);
        assert_eq!(terms[0].1.len(), 80);
    }

    #[test]
    fn calendar_keyterms_include_invite_title_and_unique_participant_names() {
        let now = Utc::now().to_rfc3339();
        let event: CalendarEvent = serde_json::from_value(json!({
            "external_id": "event",
            "account_id": "00000000-0000-0000-0000-000000000000",
            "profile": "work",
            "title": "Acme Roofing AI launch",
            "start_time": now,
            "end_time": now,
            "organizer_email": null,
            "organizer_name": "Alex Rivera",
            "attendees": [
                {"email":"sarah@example.com","display_name":"Sarah Lee","response_status":null},
                {"email":"other@example.com","display_name":"sarah lee","response_status":null}
            ],
            "meeting_url": null,
            "description": null
        }))
        .unwrap();
        assert_eq!(
            keyterms_for_calendar(&event),
            ["Acme Roofing AI launch", "Alex Rivera", "Sarah Lee"]
        );
    }
}

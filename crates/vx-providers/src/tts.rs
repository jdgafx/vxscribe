use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use vx_core::{
    AudioFormat, ProviderVendor, TtsProvider, TtsRequest, TtsResponse, VxError, VxResult,
};

use crate::common;

const DEEPGRAM_SPEAK_URL: &str = "https://api.deepgram.com/v1/speak";
const OPENAI_SPEECH_URL: &str = "https://api.openai.com/v1/audio/speech";
const ELEVENLABS_ROOT: &str = "https://api.elevenlabs.io/v1/text-to-speech";
const GEMINI_API_ROOT: &str = "https://generativelanguage.googleapis.com/v1beta/models";
const OPENROUTER_CHAT_URL: &str = "https://openrouter.ai/api/v1/chat/completions";

/// Pluggable real HTTP text-to-speech providers.
pub struct TtsRouter {
    vendor: ProviderVendor,
    default_model: String,
    client: Client,
    api_key: Option<String>,
}

impl TtsRouter {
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

    async fn synthesize_model(&self, request: TtsRequest, model: &str) -> VxResult<TtsResponse> {
        if request.text.trim().is_empty() {
            return Err(VxError::InvalidInput("TTS text cannot be empty".to_owned()));
        }
        if request.output_format == AudioFormat::M4a {
            return Err(VxError::InvalidInput(
                "TTS output must be flac, wav or ogg_opus".to_owned(),
            ));
        }
        if request.text.chars().count() > 20_000 {
            return Err(VxError::InvalidInput(
                "TTS text exceeds the 20,000 character limit".to_owned(),
            ));
        }
        match self.vendor {
            ProviderVendor::Deepgram => self.deepgram(request, model).await,
            ProviderVendor::OpenAi => self.openai(request, model).await,
            ProviderVendor::ElevenLabs => self.elevenlabs(request, model).await,
            ProviderVendor::Gemini => self.gemini(request, model).await,
            ProviderVendor::OpenRouter => self.openrouter(request, model).await,
            _ => Err(VxError::Config(format!(
                "{} does not provide text-to-speech",
                self.vendor.as_str()
            ))),
        }
    }

    async fn deepgram(&self, request: TtsRequest, model: &str) -> VxResult<TtsResponse> {
        let key = self.key()?;
        let (encoding, container, fallback_mime) = match request.output_format {
            AudioFormat::Wav => ("linear16", Some("wav"), "audio/wav"),
            AudioFormat::Flac => ("flac", None, "audio/flac"),
            AudioFormat::OggOpus => ("opus", Some("ogg"), "audio/ogg"),
            AudioFormat::M4a => unreachable!("rejected in synthesize_model"),
        };
        let mut url = Url::parse(DEEPGRAM_SPEAK_URL)
            .map_err(|_| VxError::Config("invalid Deepgram endpoint".to_owned()))?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("model", model)
                .append_pair("encoding", encoding);
            if let Some(container) = container {
                query.append_pair("container", container);
            }
            if request.output_format == AudioFormat::Wav {
                query.append_pair("sample_rate", "24000");
            }
        }
        let response = self
            .client
            .post(url)
            .header(reqwest::header::AUTHORIZATION, format!("Token {key}"))
            .json(&json!({"text": request.text}))
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let (audio_bytes, content_type) = common::response_bytes(response, self.vendor).await?;
        Ok(TtsResponse {
            provider: self.vendor,
            model_id: model.to_owned(),
            mime_type: if content_type == "application/octet-stream" {
                fallback_mime.to_owned()
            } else {
                content_type
            },
            audio_bytes,
        })
    }

    async fn openai(&self, request: TtsRequest, model: &str) -> VxResult<TtsResponse> {
        let key = self.key()?;
        let format = openai_output_format(request.output_format);
        let body = json!({
            "model": model,
            "input": request.text,
            "voice": request.voice.as_deref().unwrap_or("alloy"),
            "response_format": format,
        });
        let response = self
            .client
            .post(OPENAI_SPEECH_URL)
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let (audio_bytes, content_type) = common::response_bytes(response, self.vendor).await?;
        Ok(TtsResponse {
            provider: self.vendor,
            model_id: model.to_owned(),
            mime_type: if content_type == "application/octet-stream" {
                output_mime(request.output_format).to_owned()
            } else {
                content_type
            },
            audio_bytes,
        })
    }

    async fn elevenlabs(&self, request: TtsRequest, model: &str) -> VxResult<TtsResponse> {
        let key = self.key()?;
        let voice = request
            .voice
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| VxError::InvalidInput("ElevenLabs requires a voice ID".to_owned()))?;
        let mut url = Url::parse(&format!(
            "{ELEVENLABS_ROOT}/{}",
            encode_path_component(voice)
        ))
        .map_err(|_| VxError::Config("invalid ElevenLabs endpoint".to_owned()))?;
        url.query_pairs_mut().append_pair(
            "output_format",
            elevenlabs_output_format(request.output_format),
        );
        let response = self
            .client
            .post(url)
            .header("xi-api-key", key)
            .json(&json!({"text": request.text, "model_id": model}))
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let (audio_bytes, content_type) = common::response_bytes(response, self.vendor).await?;
        Ok(TtsResponse {
            provider: self.vendor,
            model_id: model.to_owned(),
            mime_type: if content_type == "application/octet-stream" {
                output_mime(request.output_format).to_owned()
            } else {
                content_type
            },
            audio_bytes,
        })
    }

    async fn gemini(&self, request: TtsRequest, model: &str) -> VxResult<TtsResponse> {
        let key = self.key()?;
        let voice = request.voice.as_deref().unwrap_or("Kore");
        let body = json!({
            "contents": [{"role":"user","parts":[{"text":format!("Say exactly the following text: {}", request.text)}]}],
            "generationConfig": {
                "responseModalities": ["AUDIO"],
                "speechConfig": {"voiceConfig": {"prebuiltVoiceConfig": {"voiceName": voice}}}
            }
        });
        let url = format!(
            "{GEMINI_API_ROOT}/{}:generateContent",
            encode_path_component(model)
        );
        let response = self
            .client
            .post(url)
            .header("x-goog-api-key", key)
            .json(&body)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let payload: Value = common::response_json(response, self.vendor).await?;
        let part = payload
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .and_then(|parts| {
                parts.iter().find(|p| {
                    p.pointer("/inlineData/data").is_some()
                        || p.pointer("/inline_data/data").is_some()
                })
            })
            .ok_or_else(|| VxError::Provider {
                provider: self.vendor.as_str().to_owned(),
                detail: "Gemini returned no audio output".to_owned(),
            })?;
        let data = part
            .pointer("/inlineData/data")
            .or_else(|| part.pointer("/inline_data/data"))
            .and_then(Value::as_str)
            .ok_or_else(|| VxError::Provider {
                provider: self.vendor.as_str().to_owned(),
                detail: "Gemini audio output is malformed".to_owned(),
            })?;
        let audio_bytes = STANDARD.decode(data).map_err(|_| VxError::Provider {
            provider: self.vendor.as_str().to_owned(),
            detail: "Gemini audio output is not valid base64".to_owned(),
        })?;
        if audio_bytes.is_empty() {
            return Err(VxError::Provider {
                provider: self.vendor.as_str().to_owned(),
                detail: "Gemini returned empty audio".to_owned(),
            });
        }
        let mime_type = part
            .pointer("/inlineData/mimeType")
            .or_else(|| part.pointer("/inline_data/mime_type"))
            .and_then(Value::as_str)
            .unwrap_or("audio/pcm")
            .to_owned();
        Ok(TtsResponse {
            provider: self.vendor,
            model_id: model.to_owned(),
            mime_type,
            audio_bytes,
        })
    }

    async fn openrouter(&self, request: TtsRequest, model: &str) -> VxResult<TtsResponse> {
        let key = self.key()?;
        let voice = request.voice.as_deref().unwrap_or("alloy");
        let body = openrouter_tts_body(&request, model, voice);
        let response = self
            .client
            .post(OPENROUTER_CHAT_URL)
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let status = response.status();
        if !status.is_success() {
            return Err(common::status_error(self.vendor, status));
        }
        let response_bytes = response.bytes().await.map_err(|_| VxError::Provider {
            provider: self.vendor.as_str().to_owned(),
            detail: "could not read OpenRouter audio stream".to_owned(),
        })?;
        let event_stream = std::str::from_utf8(&response_bytes).map_err(|_| VxError::Provider {
            provider: self.vendor.as_str().to_owned(),
            detail: "OpenRouter audio stream was not valid UTF-8".to_owned(),
        })?;
        let audio_bytes = parse_openrouter_audio_sse(event_stream, self.vendor)?;
        Ok(TtsResponse {
            provider: self.vendor,
            model_id: model.to_owned(),
            mime_type: output_mime(request.output_format).to_owned(),
            audio_bytes,
        })
    }
}

#[async_trait]
impl TtsProvider for TtsRouter {
    fn vendor(&self) -> ProviderVendor {
        self.vendor
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    async fn synthesize(&self, request: TtsRequest) -> VxResult<TtsResponse> {
        let model = request
            .model_id
            .clone()
            .unwrap_or_else(|| self.default_model.clone())
            .trim()
            .to_owned();
        if model.is_empty() {
            return Err(VxError::Config("TTS model cannot be empty".to_owned()));
        }
        self.synthesize_model(request, &model).await
    }
}

fn openai_output_format(format: AudioFormat) -> &'static str {
    match format {
        AudioFormat::Flac => "flac",
        AudioFormat::Wav => "wav",
        AudioFormat::OggOpus => "opus",
        AudioFormat::M4a => unreachable!("rejected in synthesize_model"),
    }
}

fn elevenlabs_output_format(format: AudioFormat) -> &'static str {
    match format {
        AudioFormat::Flac => "pcm_24000",
        AudioFormat::Wav => "wav_24000",
        AudioFormat::OggOpus => "opus_48000_128",
        AudioFormat::M4a => unreachable!("rejected in synthesize_model"),
    }
}

fn output_mime(format: AudioFormat) -> &'static str {
    match format {
        AudioFormat::Flac => "audio/flac",
        AudioFormat::Wav => "audio/wav",
        AudioFormat::OggOpus => "audio/ogg",
        AudioFormat::M4a => unreachable!("rejected in synthesize_model"),
    }
}

fn openrouter_tts_body(request: &TtsRequest, model: &str, voice: &str) -> Value {
    json!({
        "model": model,
        "messages": [{"role":"user","content":request.text}],
        "modalities": ["text", "audio"],
        "audio": {"voice": voice, "format": match request.output_format {
            AudioFormat::Flac => "flac",
            AudioFormat::Wav => "wav",
            AudioFormat::OggOpus => "opus",
            AudioFormat::M4a => unreachable!("rejected in synthesize_model"),
        }},
        "stream": true
    })
}

fn parse_openrouter_audio_sse(event_stream: &str, vendor: ProviderVendor) -> VxResult<Vec<u8>> {
    let mut encoded_audio = String::new();
    let mut saw_done = false;
    for line in event_stream.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            saw_done = true;
            break;
        }
        if data.is_empty() {
            continue;
        }
        let chunk: Value = serde_json::from_str(data).map_err(|_| VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "OpenRouter returned malformed audio stream data".to_owned(),
        })?;
        if chunk.get("error").is_some() {
            return Err(VxError::Provider {
                provider: vendor.as_str().to_owned(),
                detail: "OpenRouter audio generation failed".to_owned(),
            });
        }
        if let Some(choices) = chunk.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if let Some(data) = choice
                    .pointer("/delta/audio/data")
                    .or_else(|| choice.pointer("/delta/audio_output/data"))
                    .and_then(Value::as_str)
                {
                    encoded_audio.push_str(data);
                }
            }
        }
    }
    if !saw_done || encoded_audio.is_empty() {
        return Err(VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "OpenRouter audio stream ended before complete audio was returned".to_owned(),
        });
    }
    let bytes = STANDARD
        .decode(encoded_audio)
        .map_err(|_| VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "OpenRouter audio output was not valid base64".to_owned(),
        })?;
    if bytes.is_empty() {
        return Err(VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "OpenRouter returned empty audio".to_owned(),
        });
    }
    Ok(bytes)
}

fn encode_path_component(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_and_openrouter_build_audio_output_requests() {
        let req = TtsRequest {
            text: "Hello there".into(),
            model_id: Some("model-audio".into()),
            voice: Some("alloy".into()),
            output_format: AudioFormat::OggOpus,
        };
        let body = openrouter_tts_body(&req, "vendor/audio", "alloy");
        assert_eq!(body["modalities"][1], "audio");
        assert_eq!(body["audio"]["format"], "opus");
        assert_eq!(body["audio"]["voice"], "alloy");
        assert_eq!(body["stream"], true);
        assert_eq!(openai_output_format(AudioFormat::Flac), "flac");
        assert_eq!(openai_output_format(AudioFormat::Wav), "wav");
        assert_eq!(
            elevenlabs_output_format(AudioFormat::OggOpus),
            "opus_48000_128"
        );
    }

    #[test]
    fn path_component_is_encoded_and_empty_provider_audio_is_rejected() {
        assert_eq!(encode_path_component("voice/../id"), "voice%2F..%2Fid");
        assert_eq!(output_mime(AudioFormat::Flac), "audio/flac");
        let stream = concat!(
            "data: {\"choices\":[{\"delta\":{\"audio\":{\"data\":\"aG\"}}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"audio\":{\"data\":\"k=\"}}}]}\n",
            "data: [DONE]\n"
        );
        assert_eq!(
            parse_openrouter_audio_sse(stream, ProviderVendor::OpenRouter).unwrap(),
            b"hi"
        );
        assert!(parse_openrouter_audio_sse("data: [DONE]\n", ProviderVendor::OpenRouter).is_err());
    }
}

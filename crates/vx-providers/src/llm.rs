use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use vx_core::{
    CalendarEvent, LlmProvider, LlmRequest, LlmResponse, MeetingNotes, ProviderVendor, Transcript,
    VxError, VxResult,
};

use crate::{common, notes::MeetingNotesGenerator};

const OPENROUTER_CHAT_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const OPENAI_CHAT_URL: &str = "https://api.openai.com/v1/chat/completions";
const ANTHROPIC_MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
const GEMINI_API_ROOT: &str = "https://generativelanguage.googleapis.com/v1beta/models";

/// Pluggable real HTTP chat-completion adapters. OpenRouter remains the default when
/// selected by `ProviderVendor`; model overrides are honored for each request.
pub struct LlmRouter {
    vendor: ProviderVendor,
    default_model: String,
    client: Client,
}

impl LlmRouter {
    pub fn new(vendor: ProviderVendor, default_model: impl Into<String>) -> Self {
        Self {
            vendor,
            default_model: default_model.into(),
            client: common::http_client(),
        }
    }

    async fn complete_model(&self, request: LlmRequest, model: &str) -> VxResult<LlmResponse> {
        if request.messages.is_empty() {
            return Err(VxError::InvalidInput(
                "LLM request must contain at least one message".to_owned(),
            ));
        }
        match self.vendor {
            ProviderVendor::OpenRouter => self.openrouter(request, model).await,
            ProviderVendor::OpenAi => self.openai(request, model).await,
            ProviderVendor::Anthropic => self.anthropic(request, model).await,
            ProviderVendor::Gemini => self.gemini(request, model).await,
            _ => Err(VxError::Config(format!(
                "{} does not provide chat completions",
                self.vendor.as_str()
            ))),
        }
    }

    async fn openrouter(&self, request: LlmRequest, model: &str) -> VxResult<LlmResponse> {
        let key = common::api_key(self.vendor)?;
        let mut body = openai_compatible_body(&request, model);
        if request.expect_json {
            body["response_format"] = json!({"type":"json_object"});
        }
        let response = self
            .client
            .post(OPENROUTER_CHAT_URL)
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let value: Value = common::response_json(response, self.vendor).await?;
        parse_openai_compatible_response(value, self.vendor, model)
    }

    async fn openai(&self, request: LlmRequest, model: &str) -> VxResult<LlmResponse> {
        let key = common::api_key(self.vendor)?;
        let mut body = openai_compatible_body(&request, model);
        if request.expect_json {
            body["response_format"] = json!({"type":"json_object"});
        }
        let response = self
            .client
            .post(OPENAI_CHAT_URL)
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let value: Value = common::response_json(response, self.vendor).await?;
        parse_openai_compatible_response(value, self.vendor, model)
    }

    async fn anthropic(&self, request: LlmRequest, model: &str) -> VxResult<LlmResponse> {
        let key = common::api_key(self.vendor)?;
        let mut system = request
            .messages
            .iter()
            .filter(|m| matches!(m.role.as_str(), "system" | "developer"))
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        if request.expect_json {
            if !system.is_empty() {
                system.push_str("\n\n");
            }
            system.push_str("Return only a valid JSON object, without markdown fences or prose.");
        }
        let messages = request
            .messages
            .iter()
            .filter(|m| !matches!(m.role.as_str(), "system" | "developer"))
            .map(|m| {
                json!({
                    "role": if m.role == "assistant" {"assistant"} else {"user"},
                    "content": m.content,
                })
            })
            .collect::<Vec<_>>();
        if messages.is_empty() {
            return Err(VxError::InvalidInput(
                "Anthropic request needs a user or assistant message".to_owned(),
            ));
        }
        let mut body = json!({
            "model": model,
            "messages": messages,
            "max_tokens": request.max_tokens.unwrap_or(4096).max(1),
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature.clamp(0.0, 1.0));
        }
        let response = self
            .client
            .post(ANTHROPIC_MESSAGES_URL)
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        let value: Value = common::response_json(response, self.vendor).await?;
        parse_anthropic_response(value, self.vendor, model)
    }

    async fn gemini(&self, request: LlmRequest, model: &str) -> VxResult<LlmResponse> {
        let key = common::api_key(self.vendor)?;
        let mut system_parts = Vec::new();
        let mut contents = Vec::new();
        for message in &request.messages {
            if matches!(message.role.as_str(), "system" | "developer") {
                system_parts.push(message.content.clone());
            } else {
                contents.push(json!({
                    "role": if message.role == "assistant" {"model"} else {"user"},
                    "parts": [{"text": message.content}],
                }));
            }
        }
        if request.expect_json {
            system_parts
                .push("Return only a valid JSON object. Do not wrap it in markdown.".to_owned());
        }
        if contents.is_empty() {
            return Err(VxError::InvalidInput(
                "Gemini request needs a user or assistant message".to_owned(),
            ));
        }
        let mut generation = json!({});
        if request.expect_json {
            generation["responseMimeType"] = json!("application/json");
        }
        if let Some(temperature) = request.temperature {
            generation["temperature"] = json!(temperature.clamp(0.0, 2.0));
        }
        if let Some(max_tokens) = request.max_tokens {
            generation["maxOutputTokens"] = json!(max_tokens.max(1));
        }
        let mut body = json!({"contents": contents, "generationConfig": generation});
        if !system_parts.is_empty() {
            body["systemInstruction"] = json!({"parts":[{"text":system_parts.join("\n\n")}]});
        }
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
        let value: Value = common::response_json(response, self.vendor).await?;
        parse_gemini_response(value, self.vendor, model)
    }
}

#[async_trait]
impl LlmProvider for LlmRouter {
    fn vendor(&self) -> ProviderVendor {
        self.vendor
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    async fn complete(&self, request: LlmRequest) -> VxResult<LlmResponse> {
        let model = request
            .model_id
            .clone()
            .unwrap_or_else(|| self.default_model.clone())
            .trim()
            .to_owned();
        if model.is_empty() {
            return Err(VxError::Config("LLM model cannot be empty".to_owned()));
        }
        self.complete_model(request, &model).await
    }

    async fn generate_meeting_notes(
        &self,
        transcript: &Transcript,
        calendar_event: Option<&CalendarEvent>,
        model_override: Option<&str>,
    ) -> VxResult<MeetingNotes> {
        MeetingNotesGenerator::generate(self, transcript, calendar_event, model_override).await
    }
}

fn openai_compatible_body(request: &LlmRequest, model: &str) -> Value {
    let mut body = json!({
        "model": model,
        "messages": request.messages.iter().map(|m| json!({"role":m.role,"content":m.content})).collect::<Vec<_>>(),
    });
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature.clamp(0.0, 2.0));
    }
    if let Some(max_tokens) = request.max_tokens {
        body["max_tokens"] = json!(max_tokens.max(1));
    }
    body
}

fn parse_openai_compatible_response(
    value: Value,
    vendor: ProviderVendor,
    model: &str,
) -> VxResult<LlmResponse> {
    let content = value
        .pointer("/choices/0/message/content")
        .and_then(content_string)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "completion response contained no text".to_owned(),
        })?;
    Ok(LlmResponse {
        provider: vendor,
        model_id: value
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(model)
            .to_owned(),
        content,
        input_tokens: value
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_u64)
            .map(|n| n as u32),
        output_tokens: value
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_u64)
            .map(|n| n as u32),
    })
}

fn parse_anthropic_response(
    value: Value,
    vendor: ProviderVendor,
    model: &str,
) -> VxResult<LlmResponse> {
    let content = value
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str).unwrap_or("text") == "text")
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
        .trim()
        .to_owned();
    if content.is_empty() {
        return Err(VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "completion response contained no text".to_owned(),
        });
    }
    Ok(LlmResponse {
        provider: vendor,
        model_id: value
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(model)
            .to_owned(),
        content,
        input_tokens: value
            .pointer("/usage/input_tokens")
            .and_then(Value::as_u64)
            .map(|n| n as u32),
        output_tokens: value
            .pointer("/usage/output_tokens")
            .and_then(Value::as_u64)
            .map(|n| n as u32),
    })
}

fn parse_gemini_response(
    value: Value,
    vendor: ProviderVendor,
    model: &str,
) -> VxResult<LlmResponse> {
    let content = value
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
        .trim()
        .to_owned();
    if content.is_empty() {
        return Err(VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "completion response contained no text".to_owned(),
        });
    }
    Ok(LlmResponse {
        provider: vendor,
        model_id: model.to_owned(),
        content,
        input_tokens: value
            .pointer("/usageMetadata/promptTokenCount")
            .and_then(Value::as_u64)
            .map(|n| n as u32),
        output_tokens: value
            .pointer("/usageMetadata/candidatesTokenCount")
            .and_then(Value::as_u64)
            .map(|n| n as u32),
    })
}

fn content_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(""),
        ),
        _ => None,
    }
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
    use vx_core::LlmMessage;

    fn request(expect_json: bool) -> LlmRequest {
        LlmRequest {
            model_id: Some("model-x".into()),
            messages: vec![
                LlmMessage {
                    role: "system".into(),
                    content: "Be precise".into(),
                },
                LlmMessage {
                    role: "user".into(),
                    content: "Summarize this".into(),
                },
            ],
            temperature: Some(0.2),
            max_tokens: Some(256),
            expect_json,
        }
    }

    #[test]
    fn openrouter_and_openai_requests_keep_model_json_and_limits() {
        let req = request(true);
        let mut body = openai_compatible_body(&req, "openai/gpt-4.1-mini");
        body["response_format"] = json!({"type":"json_object"});
        assert_eq!(body["model"], "openai/gpt-4.1-mini");
        assert_eq!(body["messages"][1]["content"], "Summarize this");
        assert_eq!(body["max_tokens"], 256);
        assert_eq!(body["response_format"]["type"], "json_object");
    }

    #[test]
    fn parses_openai_anthropic_and_gemini_responses_and_rejects_empty_content() {
        let openai = json!({"model":"returned","choices":[{"message":{"content":"answer"}}],"usage":{"prompt_tokens":7,"completion_tokens":3}});
        let parsed =
            parse_openai_compatible_response(openai, ProviderVendor::OpenRouter, "requested")
                .unwrap();
        assert_eq!(parsed.model_id, "returned");
        assert_eq!(parsed.input_tokens, Some(7));
        assert_eq!(parsed.content, "answer");
        let anthropic = json!({"content":[{"type":"text","text":"hello"}],"usage":{"input_tokens":4,"output_tokens":2}});
        assert_eq!(
            parse_anthropic_response(anthropic, ProviderVendor::Anthropic, "claude")
                .unwrap()
                .output_tokens,
            Some(2)
        );
        let gemini = json!({"candidates":[{"content":{"parts":[{"text":"json"}]}}],"usageMetadata":{"promptTokenCount":8}});
        assert_eq!(
            parse_gemini_response(gemini, ProviderVendor::Gemini, "gemini")
                .unwrap()
                .input_tokens,
            Some(8)
        );
        assert!(
            parse_openai_compatible_response(json!({"choices":[]}), ProviderVendor::OpenAi, "gpt")
                .is_err()
        );
    }

    #[test]
    fn path_model_is_safely_encoded_for_gemini_endpoint() {
        assert_eq!(encode_path_component("models/foo"), "models%2Ffoo");
    }
}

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
    api_key: Option<String>,
}

impl LlmRouter {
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
            ProviderVendor::LocalCli => local_cli(request, model).await,
            _ => Err(VxError::Config(format!(
                "{} does not provide chat completions",
                self.vendor.as_str()
            ))),
        }
    }

    async fn openrouter(&self, request: LlmRequest, model: &str) -> VxResult<LlmResponse> {
        let key = self.key()?;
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
        let key = self.key()?;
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
        let key = self.key()?;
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
        let key = self.key()?;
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

const CLI_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Fixed argv for the user's own plan CLIs (same flags as meeting-recorder's helper): tools off,
/// no settings/session files, read-only sandbox. `model` is `claude`, `codex`, or `<cli>:<model>`.
pub fn cli_argv(model: &str) -> VxResult<(&'static str, Vec<String>)> {
    let (cli, sub) = model.split_once(':').unwrap_or((model, ""));
    let ok = sub.is_empty()
        || (sub.len() <= 80
            && sub.starts_with(|c: char| c.is_ascii_alphanumeric())
            && sub
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._:/-".contains(c)));
    if !ok {
        return Err(VxError::InvalidInput(
            "that CLI model name is not valid".into(),
        ));
    }
    let strs = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let (bin, mut argv) = match cli {
        "claude" => (
            "claude",
            strs(&[
                "-p",
                "--tools",
                "",
                "--setting-sources",
                "",
                "--disable-slash-commands",
                "--strict-mcp-config",
                "--no-session-persistence",
            ]),
        ),
        "codex" => (
            "codex",
            strs(&[
                "exec",
                "-s",
                "read-only",
                "--skip-git-repo-check",
                "--ephemeral",
                "--ignore-user-config",
                "--ignore-rules",
                "--color",
                "never",
            ]),
        ),
        _ => {
            return Err(VxError::InvalidInput(
                "local CLI model must be claude or codex (optionally claude:<model>)".into(),
            ));
        }
    };
    if !sub.is_empty() {
        argv.extend([
            if bin == "claude" { "--model" } else { "-m" }.to_string(),
            sub.to_string(),
        ]);
    }
    if bin == "codex" {
        argv.push("-".into()); // prompt on stdin
    }
    Ok((bin, argv))
}

/// `systemd --user` has a thin PATH, so also look where these CLIs install themselves.
pub fn find_cli(bin: &str) -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .chain(home.iter().flat_map(|h| {
            [
                h.join(".local/bin"),
                h.join(".bun/bin"),
                h.join(".npm-global/bin"),
            ]
        }))
        .chain([std::path::PathBuf::from("/usr/local/bin")])
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

async fn local_cli(request: LlmRequest, model: &str) -> VxResult<LlmResponse> {
    let (bin, argv) = cli_argv(model)?;
    let path = find_cli(bin).ok_or_else(|| {
        VxError::Config(format!("the {bin} command was not found on this computer"))
    })?;
    let mut prompt = request
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    if request.expect_json {
        prompt.push_str("\n\nReturn only a valid JSON object, without markdown fences or prose.");
    }
    let content = run_cli(&path, &argv, &prompt).await?;
    Ok(LlmResponse {
        provider: ProviderVendor::LocalCli,
        model_id: model.to_owned(),
        content,
        input_tokens: None,
        output_tokens: None,
    })
}

/// No shell, empty temp cwd, and every secret-looking variable removed: the plan login lives in
/// the CLI's own files, and the CLI must not see our provider keys.
async fn run_cli(path: &std::path::Path, argv: &[String], prompt: &str) -> VxResult<String> {
    use tokio::io::AsyncWriteExt;
    let fail = |detail: String| VxError::Provider {
        provider: ProviderVendor::LocalCli.as_str().to_owned(),
        detail,
    };
    let cwd = std::env::temp_dir().join(format!(
        "vx-notes-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    std::fs::create_dir_all(&cwd)?;
    let secret = |k: &str| {
        let up = k.to_ascii_uppercase();
        ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL"]
            .iter()
            .any(|w| up.contains(w))
    };
    let spawned = tokio::process::Command::new(path)
        .args(argv)
        .current_dir(&cwd)
        .env_clear()
        .envs(std::env::vars().filter(|(k, _)| !secret(k)))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let result = async {
        let mut child = spawned.map_err(|e| fail(format!("could not start the CLI: {e}")))?;
        // One timeout over write + wait: a CLI that stops reading stdin must not hang the job.
        let io = async move {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(prompt.as_bytes()).await;
            } // dropped here: EOF
            child.wait_with_output().await
        };
        let out = tokio::time::timeout(CLI_TIMEOUT, io)
            .await
            .map_err(|_| fail("the CLI took longer than 5 minutes and was stopped".into()))?
            .map_err(|e| fail(format!("the CLI failed: {e}")))?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let tail: String = err
                .trim()
                .chars()
                .rev()
                .take(300)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            return Err(fail(format!("the CLI stopped with an error: {tail}")));
        }
        if text.is_empty() {
            return Err(fail("the CLI sent back nothing".into()));
        }
        Ok(text)
    }
    .await;
    let _ = std::fs::remove_dir_all(&cwd);
    result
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
        host_name: Option<&str>,
    ) -> VxResult<MeetingNotes> {
        MeetingNotesGenerator::generate(self, transcript, calendar_event, model_override, host_name)
            .await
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

    #[test]
    fn cli_models_map_to_fixed_argv() {
        let (bin, argv) = cli_argv("claude").unwrap();
        assert_eq!(bin, "claude");
        assert!(argv.contains(&"--tools".to_string()) && !argv.contains(&"--model".to_string()));
        let (bin, argv) = cli_argv("codex:gpt-5").unwrap();
        assert_eq!(bin, "codex");
        assert_eq!(argv[argv.len() - 3..], ["-m", "gpt-5", "-"]);
        assert!(cli_argv("bash").is_err());
        assert!(cli_argv("claude:--dangerously-skip-permissions").is_err());
        assert!(cli_argv("claude:a b").is_err());
    }

    #[tokio::test]
    async fn cli_gets_prompt_on_stdin_without_secrets_in_env() {
        let dir = std::env::temp_dir().join(format!("vx-cli-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-cli");
        // Echo stdin, then list env names that look secret (there must be none).
        std::fs::write(
            &script,
            "#!/bin/sh\ncat\nenv | cut -d= -f1 | grep -iE 'KEY|TOKEN|SECRET' || true\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = run_cli(&script, &[], "hello notes").await.unwrap();
        assert_eq!(out, "hello notes");
        std::fs::write(&script, "#!/bin/sh\necho boom >&2\nexit 3\n").unwrap();
        let err = run_cli(&script, &[], "x").await.unwrap_err().to_string();
        assert!(err.contains("boom"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

//! Free Deepgram key check: `GET /v1/projects` with the key. It lists the account's projects,
//! costs nothing (no audio, no credits) and answers 401/403 for a key Deepgram does not accept.
//! The key is sent only in the `Authorization` header and never appears in a message.

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::Value;

pub const DEEPGRAM_PROJECTS_URL: &str = "https://api.deepgram.com/v1/projects";

/// What Deepgram said about a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyCheck {
    /// Accepted; how many projects the key can see.
    Valid { projects: usize },
    /// Deepgram answered 401 or 403.
    Refused { status: u16 },
    /// Any other HTTP answer, shown as it is.
    Unexpected { status: u16 },
    /// No HTTP answer at all (offline, DNS, reset, timeout).
    Unreachable,
}

impl KeyCheck {
    pub fn is_valid(&self) -> bool {
        matches!(self, KeyCheck::Valid { .. })
    }

    /// One plain sentence for the person (never contains the key).
    pub fn message(&self) -> String {
        match self {
            KeyCheck::Valid { projects } => format!(
                "Deepgram accepted the key ({projects} project{}).",
                if *projects == 1 { "" } else { "s" }
            ),
            KeyCheck::Refused { status } => {
                format!("Deepgram refused this key (HTTP {status}). Check it was copied in full.")
            }
            KeyCheck::Unexpected { status } => {
                format!("Deepgram answered HTTP {status}; the key could not be checked.")
            }
            KeyCheck::Unreachable => {
                "Could not reach api.deepgram.com (offline?). The key was not checked.".into()
            }
        }
    }
}

/// Map Deepgram's answer to a [`KeyCheck`]. `body` is the JSON of a 200 answer.
pub fn classify(status: StatusCode, body: Option<&Value>) -> KeyCheck {
    if status.is_success() {
        let projects = body
            .and_then(|b| b.get("projects"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        KeyCheck::Valid { projects }
    } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        KeyCheck::Refused { status: status.as_u16() }
    } else {
        KeyCheck::Unexpected { status: status.as_u16() }
    }
}

/// Check `key` against `url` (normally [`DEEPGRAM_PROJECTS_URL`]).
pub async fn check_deepgram_key_at(url: &str, key: &str) -> KeyCheck {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_default();
    let response = match client
        .get(url)
        .header(reqwest::header::AUTHORIZATION, format!("Token {key}"))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return KeyCheck::Unreachable,
    };
    let status = response.status();
    let body = if status.is_success() {
        response.json::<Value>().await.ok()
    } else {
        None
    };
    classify(status, body.as_ref())
}

pub async fn check_deepgram_key(key: &str) -> KeyCheck {
    check_deepgram_key_at(DEEPGRAM_PROJECTS_URL, key).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn answers_map_to_plain_outcomes() {
        let body = json!({ "projects": [{ "project_id": "a" }, { "project_id": "b" }] });
        assert_eq!(classify(StatusCode::OK, Some(&body)), KeyCheck::Valid { projects: 2 });
        assert_eq!(classify(StatusCode::UNAUTHORIZED, None), KeyCheck::Refused { status: 401 });
        assert_eq!(classify(StatusCode::FORBIDDEN, None), KeyCheck::Refused { status: 403 });
        assert_eq!(
            classify(StatusCode::TOO_MANY_REQUESTS, None),
            KeyCheck::Unexpected { status: 429 }
        );
        assert!(KeyCheck::Valid { projects: 1 }.message().contains("1 project)"));
        assert!(KeyCheck::Refused { status: 401 }.message().contains("refused"));
    }

    /// A real socket answering like Deepgram: the request carries `Token <key>` and the key
    /// never shows up in the outcome's message.
    #[tokio::test]
    async fn sends_the_key_as_a_token_header_and_reads_the_answer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            let body = r#"{"projects":[{"project_id":"p1","name":"x"}]}"#;
            let reply = if req.contains("authorization: token secret-key-123") {
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else {
                "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into()
            };
            sock.write_all(reply.as_bytes()).await.unwrap();
        });
        let out = check_deepgram_key_at(&format!("http://{addr}/v1/projects"), "secret-key-123").await;
        server.await.unwrap();
        assert_eq!(out, KeyCheck::Valid { projects: 1 });
        assert!(!out.message().contains("secret-key-123"));
    }

    #[tokio::test]
    async fn no_answer_is_unreachable() {
        // Bound then dropped: nothing listens there.
        let addr = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        assert_eq!(
            check_deepgram_key_at(&format!("http://{addr}/v1/projects"), "k").await,
            KeyCheck::Unreachable
        );
    }
}

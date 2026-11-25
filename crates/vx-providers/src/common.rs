use std::path::Path;

use reqwest::{Response, StatusCode};
use serde::de::DeserializeOwned;
use vx_core::{ProviderVendor, SecretStore, VxError, VxResult, XdgPaths};

/// Shared client for every provider call: a stalled connection must fail (and the job retry)
/// instead of hanging the pipeline forever.
pub(crate) fn http_client() -> reqwest::Client {
    client_with_read_timeout(std::time::Duration::from_secs(300))
}

// Per-read, not total: Deepgram can think for a minute on a long file and a long notes reply
// streams nothing until done, but a dead connection stops delivering bytes entirely.
fn client_with_read_timeout(read: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(read)
        .build()
        .unwrap_or_default()
}

pub(crate) fn api_key(vendor: ProviderVendor) -> VxResult<String> {
    api_key_with(vendor, XdgPaths::resolve().ok().as_ref())
}

/// Keys saved in the app's `secrets.json` win over env/profile discovery. Read on every call so
/// a key added in the UI works without a restart, and so `systemd --user` (no shell env) works.
fn api_key_with(vendor: ProviderVendor, paths: Option<&XdgPaths>) -> VxResult<String> {
    paths
        .and_then(|p| SecretStore::load(p).ok())
        .unwrap_or_default()
        .resolve_provider_key(vendor)
        .map(|(key, _)| key)
        .ok_or_else(|| VxError::MissingCredential {
            provider: vendor.as_str().to_owned(),
            detail: "API key is not configured".to_owned(),
        })
}

pub(crate) fn safe_request_error(vendor: ProviderVendor) -> VxError {
    VxError::Provider {
        provider: vendor.as_str().to_owned(),
        detail: "network request failed".to_owned(),
    }
}

pub(crate) fn status_error(vendor: ProviderVendor, status: StatusCode) -> VxError {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        VxError::Auth {
            provider: vendor.as_str().to_owned(),
            detail: format!("provider returned HTTP {status}"),
        }
    } else {
        VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: format!("provider returned HTTP {status}"),
        }
    }
}

pub(crate) async fn response_json<T: DeserializeOwned>(
    response: Response,
    vendor: ProviderVendor,
) -> VxResult<T> {
    let status = response.status();
    if !status.is_success() {
        // Do not include provider bodies or request URLs in errors: they can contain
        // private user data or credentials echoed by a misconfigured proxy.
        return Err(status_error(vendor, status));
    }
    response.json::<T>().await.map_err(|_| VxError::Provider {
        provider: vendor.as_str().to_owned(),
        detail: "provider returned malformed JSON".to_owned(),
    })
}

pub(crate) async fn response_bytes(
    response: Response,
    vendor: ProviderVendor,
) -> VxResult<(Vec<u8>, String)> {
    let status = response.status();
    if !status.is_success() {
        return Err(status_error(vendor, status));
    }
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .split(';')
        .next()
        .unwrap_or("application/octet-stream")
        .to_owned();
    let bytes = response.bytes().await.map_err(|_| VxError::Provider {
        provider: vendor.as_str().to_owned(),
        detail: "could not read provider response".to_owned(),
    })?;
    if bytes.is_empty() {
        return Err(VxError::Provider {
            provider: vendor.as_str().to_owned(),
            detail: "provider returned empty audio".to_owned(),
        });
    }
    Ok((bytes.to_vec(), mime))
}

/// Largest file each vendor takes in one request. Deepgram and AssemblyAI get the file streamed
/// from disk; the others get it whole (multipart or base64 JSON), so it is read into memory.
pub(crate) const MAX_STREAMED_AUDIO: u64 = 2_000_000_000; // Deepgram: 2 GB per file
pub(crate) const MAX_UPLOAD_AUDIO: u64 = 25_000_000; // OpenAI and Groq: 25 MB per upload
/// Gemini: 20 MB per inline request, and base64 adds a third.
pub(crate) const MAX_INLINE_AUDIO: u64 = 14_000_000;

/// Refuses an empty file, or one over the vendor's limit with a non-retried error that says what to
/// do, before anything is read into memory or sent.
pub(crate) async fn audio_len(path: &Path, vendor: ProviderVendor, max: u64) -> VxResult<u64> {
    let len = tokio::fs::metadata(path)
        .await
        .map_err(|_| VxError::Audio("could not read audio file".to_owned()))?
        .len();
    if len == 0 {
        return Err(VxError::Audio("audio file is empty".to_owned()));
    }
    if len > max {
        // shortcut: no audio splitting (compressed audio needs a decoder to cut cleanly); add
        // chunked uploads for these vendors if long meetings must go through them.
        return Err(VxError::InvalidInput(format!(
            "the recording is {} MB but {} takes at most {} MB per file; choose Deepgram or \
             AssemblyAI for long meetings in Settings, then Retry",
            len.div_ceil(1_000_000),
            vendor.as_str(),
            max / 1_000_000
        )));
    }
    Ok(len)
}

pub(crate) async fn read_audio(path: &Path, vendor: ProviderVendor, max: u64) -> VxResult<Vec<u8>> {
    audio_len(path, vendor, max).await?;
    tokio::fs::read(path)
        .await
        .map_err(|_| VxError::Audio("could not read audio file".to_owned()))
}

/// Attach the file as a body read from disk while it uploads, with its exact Content-Length
/// (a bare file stream would go out chunked).
pub(crate) async fn stream_audio(
    request: reqwest::RequestBuilder,
    path: &Path,
    vendor: ProviderVendor,
) -> VxResult<reqwest::RequestBuilder> {
    let len = audio_len(path, vendor, MAX_STREAMED_AUDIO).await?;
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| VxError::Audio("could not read audio file".to_owned()))?;
    Ok(request
        .header(reqwest::header::CONTENT_LENGTH, len)
        .body(reqwest::Body::from(file)))
}

pub(crate) fn audio_content_type(format: vx_core::AudioFormat) -> &'static str {
    format.mime_type()
}

pub(crate) fn parse_json_content(content: &str) -> VxResult<serde_json::Value> {
    let trimmed = content.trim();
    let body = if let Some(rest) = trimmed.strip_prefix("```json") {
        rest.strip_suffix("```").unwrap_or(rest).trim()
    } else if let Some(rest) = trimmed.strip_prefix("```") {
        rest.strip_suffix("```").unwrap_or(rest).trim()
    } else {
        trimmed
    };
    serde_json::from_str(body).map_err(VxError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn long_recordings_are_refused_up_front_where_the_vendor_cannot_take_them() {
        let path = std::env::temp_dir().join(format!("vx-long-{}.ogg", std::process::id()));
        // ~3 hours of Opus at 24 kbps, sparse: no disk or memory is used.
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(32_400_000).unwrap();
        let err = read_audio(&path, ProviderVendor::OpenAi, MAX_UPLOAD_AUDIO)
            .await
            .unwrap_err();
        assert!(matches!(err, VxError::InvalidInput(_)), "{err}");
        let msg = err.to_string();
        assert!(
            msg.contains("33 MB") && msg.contains("at most 25 MB"),
            "{msg}"
        );
        let err = read_audio(&path, ProviderVendor::Gemini, MAX_INLINE_AUDIO).await;
        assert!(matches!(err, Err(VxError::InvalidInput(_))));
        file.set_len(0).unwrap();
        let req = reqwest::Client::new().post("http://127.0.0.1:9/");
        assert!(matches!(
            stream_audio(req, &path, ProviderVendor::Deepgram).await,
            Err(VxError::Audio(_))
        ));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn streamed_audio_is_sent_with_its_length_not_chunked() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let path = std::env::temp_dir().join(format!("vx-stream-{}.ogg", std::process::id()));
        std::fs::write(&path, vec![7u8; 300_000]).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 65536];
            while buf.len() < 300_000 {
                let n = sock.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            String::from_utf8_lossy(&buf[..buf.len().min(2000)]).to_ascii_lowercase()
        });
        let req = reqwest::Client::new().post(format!("http://{addr}/listen"));
        let req = stream_audio(req, &path, ProviderVendor::Deepgram)
            .await
            .unwrap();
        assert!(req.send().await.unwrap().status().is_success());
        let head = server.await.unwrap();
        assert!(head.contains("content-length: 300000"), "{head}");
        assert!(!head.contains("transfer-encoding"), "{head}");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_server_that_never_answers_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_held, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        let client = client_with_read_timeout(std::time::Duration::from_millis(300));
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.get(format!("http://{addr}/")).send(),
        )
        .await;
        assert!(
            matches!(outcome, Ok(Err(_))),
            "request must fail on its own read timeout, not hang"
        );
    }

    #[test]
    fn provider_key_comes_from_the_app_secret_store() {
        let root = std::env::temp_dir().join(format!(
            "vx-providers-keys-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
        ));
        let paths = XdgPaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            recordings_dir: root.join("data/recordings"),
            config_file: root.join("config/config.json"),
            secrets_file: root.join("config/secrets.json"),
            db_file: root.join("data/vxscribe.db"),
        };
        let mut store = SecretStore::default();
        store.set_api_key("OPENROUTER_API_KEY", "sk-or-from-secrets-json");
        store.save(&paths).unwrap();
        let key = api_key_with(ProviderVendor::OpenRouter, Some(&paths)).unwrap();
        // No assert_eq: on failure it would print whatever real key the env supplied.
        assert!(
            key == "sk-or-from-secrets-json",
            "key did not come from secrets.json"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

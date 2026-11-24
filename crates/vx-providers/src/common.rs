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

pub(crate) async fn read_audio(path: &Path) -> VxResult<Vec<u8>> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| VxError::Audio("could not read audio file".to_owned()))?;
    if bytes.is_empty() {
        return Err(VxError::Audio("audio file is empty".to_owned()));
    }
    Ok(bytes)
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

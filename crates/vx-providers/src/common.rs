use std::path::Path;

use reqwest::{Response, StatusCode};
use serde::de::DeserializeOwned;
use vx_core::{ProviderVendor, SecretStore, VxError, VxResult};

pub(crate) fn api_key(vendor: ProviderVendor) -> VxResult<String> {
    SecretStore::default()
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

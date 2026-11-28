use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use serde_json::json;
use vx_core::{PairedDevice, VxResult, XdgPaths};

use crate::pairing::verify_bearer_token;
use crate::server::{ApiError, AppState};

/// Who is calling the API; inserted as a request extension by [`require_caller`].
#[derive(Debug, Clone)]
pub enum Caller {
    /// The desktop owner: over loopback AND holding the owner token (another local account can
    /// reach loopback too, but cannot read the token file).
    LocalOwner,
    /// A paired phone authenticated by its 256-bit bearer token.
    Device(PairedDevice),
}

/// The VX Scribe Chrome extension's ID, fixed by the public `key` in `extension/manifest.json`
/// (the same ID wherever the folder is loaded from). Its pages and offscreen document send
/// `Origin: chrome-extension://<this>`; no other extension's origin is trusted.
pub const EXTENSION_ID: &str = "ceoaaengebmlofhfbgihcbcpbpjoemak";

/// Loopback peer AND loopback `Host` (blocks DNS rebinding) AND no proxy header
/// (`tailscale serve` forwards remote traffic from 127.0.0.1) AND no foreign `Origin`
/// (blocks cross-site POSTs and cross-site WebSockets from pages open in the desktop browser;
/// the VX Scribe extension's own origin is allowed, and it still needs the owner token).
pub fn is_local_owner(peer: SocketAddr, headers: &HeaderMap) -> bool {
    let header_str = |name| headers.get(name).and_then(|v| v.to_str().ok());
    peer.ip().is_loopback()
        && !headers.contains_key("x-forwarded-for")
        && !headers.contains_key(header::FORWARDED)
        && header_str(header::HOST).is_some_and(is_loopback_authority)
        && headers.get(header::ORIGIN).is_none_or(|_| {
            header_str(header::ORIGIN).is_some_and(|o| {
                o.strip_prefix("http://").is_some_and(is_loopback_authority)
                    || is_extension_origin(o)
            })
        })
}

fn is_extension_origin(origin: &str) -> bool {
    origin
        .strip_prefix("chrome-extension://")
        .map(|rest| rest.trim_end_matches('/'))
        == Some(EXTENSION_ID)
}

fn is_loopback_authority(authority: &str) -> bool {
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority.rsplit_once(':').map_or(authority, |(h, _)| h),
    };
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// `<config>/owner_token`, 0600 inside the 0700 config dir. Created on first use.
pub fn load_or_create_owner_token(paths: &XdgPaths) -> VxResult<String> {
    let path = paths.config_dir.join("owner_token");
    if let Ok(saved) = std::fs::read_to_string(&path) {
        let saved = saved.trim();
        if saved.len() >= 43 {
            return Ok(saved.to_owned());
        }
    }
    std::fs::create_dir_all(&paths.config_dir)?;
    std::fs::set_permissions(&paths.config_dir, std::fs::Permissions::from_mode(0o700))?;
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    let token = URL_SAFE_NO_PAD.encode(raw);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(token.as_bytes())?;
    Ok(token)
}

/// A 0600 page (in the 0700 config dir) that forwards the browser to the UI with the owner token in the URL fragment
/// (never sent to the server, never in `xdg-open`'s world-readable argv). The UI keeps it and
/// strips it from the address bar.
pub fn write_open_page(paths: &XdgPaths, ui_url: &str, token: &str) -> VxResult<PathBuf> {
    let path = paths.config_dir.join("open.html");
    let target = format!("{ui_url}/#token={token}");
    let page = format!(
        "<!doctype html><meta charset=utf-8><meta http-equiv=refresh content=\"0;url={target}\">\
         <title>Opening VXScribe</title><a href=\"{target}\">Open VXScribe</a>"
    );
    let _ = std::fs::remove_file(&path); // recreate so the 0600 mode always applies
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(page.as_bytes())?;
    Ok(path)
}

fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// Subprotocol that carries the bearer token on a WebSocket handshake; the server only ever
/// echoes [`WS_PROTOCOL`], never this one.
pub const WS_BEARER_PREFIX: &str = "vx-bearer.";
pub const WS_PROTOCOL: &str = "vx-levels";

fn bearer_token(req: &Request) -> Option<&str> {
    let from_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    // Browsers cannot set headers on a WebSocket handshake, so the UI offers the token as the
    // subprotocol `vx-bearer.<token>` (never in the URL, which logs and proxies keep).
    let from_protocol = || {
        req.headers()
            .get_all(header::SEC_WEBSOCKET_PROTOCOL)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .find_map(|p| p.trim().strip_prefix(WS_BEARER_PREFIX))
    };
    from_header.or_else(from_protocol).map(str::trim)
}

pub async fn require_caller(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> Response {
    let owner = bearer_token(&req).is_some_and(|t| same_secret(t, &state.owner_token));
    let caller = if owner && is_local_owner(peer, req.headers()) {
        Caller::LocalOwner
    } else {
        match bearer_token(&req).map(|t| verify_bearer_token(&state.db, t)) {
            Some(Ok(Some(device))) => Caller::Device(device),
            Some(Err(err)) => return ApiError::Vx(err).into_response(),
            _ => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "pair this device first: valid Bearer token required" })),
                )
                    .into_response();
            }
        }
    };
    req.extensions_mut().insert(caller);
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_static(v));
        }
        h
    }

    const LOOPBACK: &str = "127.0.0.1:50000";

    #[test]
    fn owner_token_is_private_and_stable_and_the_launch_page_keeps_it_off_argv() {
        let (state, root) = crate::test_support::test_state();
        let mut paths = state.paths.clone();
        paths.config_dir = root.join("fresh-config");
        let token = load_or_create_owner_token(&paths).unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(&token).unwrap().len(), 32);
        assert_eq!(load_or_create_owner_token(&paths).unwrap(), token);
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&paths.config_dir.join("owner_token")), 0o600);
        assert_eq!(mode(&paths.config_dir), 0o700);

        let page = write_open_page(&paths, "http://127.0.0.1:47821", &token).unwrap();
        assert_eq!(mode(&page), 0o600);
        assert!(!page.to_string_lossy().contains(&token));
        let html = std::fs::read_to_string(&page).unwrap();
        assert!(html.contains(&format!("http://127.0.0.1:47821/#token={token}")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn loopback_owner_rules() {
        let lo: SocketAddr = LOOPBACK.parse().unwrap();
        let lo6: SocketAddr = "[::1]:50000".parse().unwrap();
        let remote: SocketAddr = "100.117.229.103:50000".parse().unwrap();

        assert!(is_local_owner(lo, &headers(&[("host", "127.0.0.1:47821")])));
        assert!(is_local_owner(lo, &headers(&[("host", "localhost:47821")])));
        assert!(is_local_owner(lo6, &headers(&[("host", "[::1]:47821")])));
        assert!(is_local_owner(
            lo,
            &headers(&[
                ("host", "127.0.0.1:47821"),
                ("origin", "http://127.0.0.1:47821")
            ])
        ));

        // Remote peer, missing Host, DNS-rebound Host, tailscale-serve proxy, foreign/null Origin.
        assert!(!is_local_owner(
            remote,
            &headers(&[("host", "127.0.0.1:47821")])
        ));
        assert!(!is_local_owner(lo, &HeaderMap::new()));
        assert!(!is_local_owner(
            lo,
            &headers(&[("host", "evil.example:47821")])
        ));
        assert!(!is_local_owner(
            lo,
            &headers(&[("host", "localhost.evil.example")])
        ));
        assert!(!is_local_owner(
            lo,
            &headers(&[
                ("host", "127.0.0.1:47821"),
                ("x-forwarded-for", "100.117.229.103")
            ])
        ));
        assert!(!is_local_owner(
            lo,
            &headers(&[
                ("host", "127.0.0.1:47821"),
                ("origin", "https://evil.example")
            ])
        ));
        assert!(!is_local_owner(
            lo,
            &headers(&[("host", "127.0.0.1:47821"), ("origin", "null")])
        ));

        // The VX Scribe extension (pinned ID) is trusted; any other extension is not.
        assert!(is_local_owner(
            lo,
            &headers(&[
                ("host", "127.0.0.1:47821"),
                (
                    "origin",
                    "chrome-extension://ceoaaengebmlofhfbgihcbcpbpjoemak"
                )
            ])
        ));
        for foreign in [
            "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "chrome-extension://ceoaaengebmlofhfbgihcbcpbpjoemak.evil.example",
            "moz-extension://ceoaaengebmlofhfbgihcbcpbpjoemak",
            "https://ceoaaengebmlofhfbgihcbcpbpjoemak",
        ] {
            let mut h = headers(&[("host", "127.0.0.1:47821")]);
            h.insert("origin", HeaderValue::from_str(foreign).unwrap());
            assert!(!is_local_owner(lo, &h), "{foreign}");
        }
        // Remote peers are refused whatever the origin.
        assert!(!is_local_owner(
            remote,
            &headers(&[
                ("host", "127.0.0.1:47821"),
                (
                    "origin",
                    "chrome-extension://ceoaaengebmlofhfbgihcbcpbpjoemak"
                )
            ])
        ));
    }
}

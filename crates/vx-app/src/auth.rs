use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::Json;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use vx_core::PairedDevice;

use crate::pairing::verify_bearer_token;
use crate::server::{ApiError, AppState};

/// Who is calling the API; inserted as a request extension by [`require_caller`].
#[derive(Debug, Clone)]
pub enum Caller {
    /// The desktop owner, talking to the daemon over loopback.
    LocalOwner,
    /// A paired phone authenticated by its 256-bit bearer token.
    Device(PairedDevice),
}

/// Loopback peer AND loopback `Host` (blocks DNS rebinding) AND no proxy header
/// (`tailscale serve` forwards remote traffic from 127.0.0.1) AND no foreign `Origin`
/// (blocks cross-site POSTs and cross-site WebSockets from pages open in the desktop browser).
pub fn is_local_owner(peer: SocketAddr, headers: &HeaderMap) -> bool {
    let header_str = |name| headers.get(name).and_then(|v| v.to_str().ok());
    peer.ip().is_loopback()
        && !headers.contains_key("x-forwarded-for")
        && !headers.contains_key(header::FORWARDED)
        && header_str(header::HOST).is_some_and(is_loopback_authority)
        && headers.get(header::ORIGIN).is_none_or(|_| {
            header_str(header::ORIGIN)
                .and_then(|o| o.strip_prefix("http://"))
                .is_some_and(is_loopback_authority)
        })
}

fn is_loopback_authority(authority: &str) -> bool {
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority.rsplit_once(':').map_or(authority, |(h, _)| h),
    };
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn bearer_token(req: &Request) -> Option<&str> {
    let from_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    // Browsers cannot set headers on a WebSocket handshake, so only the WS route takes `?token=`.
    let from_query = || {
        (req.uri().path() == "/ws/levels")
            .then(|| req.uri().query())
            .flatten()
            .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("token=")))
    };
    from_header.or_else(from_query).map(str::trim)
}

pub async fn require_caller(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> Response {
    let caller = if is_local_owner(peer, req.headers()) {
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
    }
}

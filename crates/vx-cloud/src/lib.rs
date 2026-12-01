//! Native cloud integrations with zero external CLI dependencies (`rclone` / `gws` never used):
//! - OAuth 2.0 + PKCE loopback callback (Google Workspace/Personal + Microsoft 365/Outlook).
//! - Google Drive REST API v3 publisher (per-meeting folder, `01..04` files, `INDEX.md`).
//! - Calendar reading (Google Calendar v3, Microsoft Graph calendarView, Apple iCloud CalDAV, ICS feeds).
//! - Deterministic per-meeting account routing (Work vs Personal + 1-click override).

pub mod calendar;
pub mod credentials;
pub mod google_drive;
pub mod oauth;
pub mod router;

pub use calendar::NativeCalendarAggregator;
pub use credentials::{
    CALDAV_PASSWORD_KEY, CALDAV_URL_KEY, CredentialSource, ICS_URL_KEY, SecretStoreCredentials,
};
pub use google_drive::{
    NativeGoogleDrivePublisher, recording_name, remove_local_index_entry,
    write_local_meeting_folder,
};
pub use oauth::{LoopbackListener, OAuthPkceChallenge, OAuthPkceFlow, OAuthProviderConfig};
pub use router::{AccountRouter, RouteDecision};

use std::time::Duration;

use vx_core::{VxError, VxResult};

/// Shared HTTP client: rustls, no automatic redirects (Drive's `308 Resume Incomplete` must reach
/// us, and bearer/basic credentials must never follow a redirect to another host).
pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        // Per-read, not total: a total deadline would kill long media downloads/uploads.
        .read_timeout(Duration::from_secs(60))
        .build()
        .expect("static reqwest client config is valid")
}

/// Map a transport error without its URL (private ICS URLs and query strings are secrets).
pub(crate) fn net_err(service: &str, e: reqwest::Error) -> VxError {
    VxError::Cloud {
        service: service.into(),
        detail: e.without_url().to_string(),
    }
}

/// Fail closed on any non-2xx status, keeping a short body excerpt for diagnosis.
pub(crate) async fn ensure_ok(
    resp: reqwest::Response,
    service: &str,
) -> VxResult<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    let excerpt: String = body.chars().take(300).collect();
    Err(VxError::Cloud {
        service: service.into(),
        detail: format!("HTTP {status}: {excerpt}"),
    })
}

/// Accept a server-provided follow-up URL (pagination link, upload session, CalDAV href) only when
/// it stays on the configured scheme + host, so credentials are never sent elsewhere.
/// `allow_sibling` (CalDAV only) also accepts hosts under the base's parent domain, e.g. iCloud's
/// `caldav.icloud.com` -> `p42-caldav.icloud.com`.
pub(crate) fn same_site_url(
    base: &url::Url,
    link: &str,
    service: &str,
    allow_sibling: bool,
) -> VxResult<url::Url> {
    let joined = base.join(link).map_err(|e| VxError::Cloud {
        service: service.into(),
        detail: format!("invalid follow-up url: {e}"),
    })?;
    let (Some(bh), Some(jh)) = (base.host_str(), joined.host_str()) else {
        return Err(VxError::Cloud {
            service: service.into(),
            detail: "follow-up url has no host".into(),
        });
    };
    let is_dns = matches!(base.host(), Some(url::Host::Domain(_)));
    let parent = bh
        .split_once('.')
        .map(|(_, rest)| rest)
        .filter(|r| allow_sibling && is_dns && r.contains('.'));
    let host_ok = jh == bh || parent.is_some_and(|p| jh.ends_with(&format!(".{p}")));
    if joined.scheme() != base.scheme()
        || joined.port_or_known_default() != base.port_or_known_default()
        || !host_ok
    {
        return Err(VxError::Cloud {
            service: service.into(),
            detail: format!("refusing follow-up url on foreign host {jh}"),
        });
    }
    Ok(joined)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use chrono::Utc;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use uuid::Uuid;
    use vx_core::{AccountProfile, CloudAccountKind, ConnectedAccount, VxError, VxResult};

    use crate::CredentialSource;

    #[derive(Debug, Clone)]
    pub struct Recorded {
        pub method: String,
        pub target: String,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl Recorded {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
        pub fn body_str(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }
    }

    pub struct Canned {
        pub status: u16,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    pub fn json(status: u16, body: &str) -> Canned {
        Canned {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.as_bytes().to_vec(),
        }
    }

    pub fn raw(status: u16, headers: &[(&str, &str)], body: &str) -> Canned {
        Canned {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.as_bytes().to_vec(),
        }
    }

    /// Minimal HTTP/1.1 mock: serves canned responses strictly in order (`Connection: close`)
    /// and records every request. Extra requests get a 599 so tests fail loudly.
    pub struct MockServer {
        pub base: String,
        requests: Arc<Mutex<Vec<Recorded>>>,
    }

    impl MockServer {
        pub async fn start(build: impl FnOnce(&str) -> Vec<Canned>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let mut queue: std::collections::VecDeque<Canned> = build(&base).into();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let rec = requests.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        continue;
                    }
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let target = parts.next().unwrap_or_default().to_string();
                    let mut headers = Vec::new();
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).await.unwrap();
                        let h = h.trim_end();
                        if h.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            headers.push((k.trim().to_string(), v.trim().to_string()));
                        }
                    }
                    let len = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, v)| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    let mut body = vec![0u8; len];
                    reader.read_exact(&mut body).await.unwrap();
                    rec.lock().unwrap().push(Recorded {
                        method,
                        target,
                        headers,
                        body,
                    });
                    let resp = queue
                        .pop_front()
                        .unwrap_or_else(|| raw(599, &[], "unexpected"));
                    let mut out = format!(
                        "HTTP/1.1 {} Mock\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp.status,
                        resp.body.len()
                    );
                    for (k, v) in &resp.headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str("\r\n");
                    let mut stream = reader.into_inner();
                    stream.write_all(out.as_bytes()).await.unwrap();
                    stream.write_all(&resp.body).await.unwrap();
                    let _ = stream.shutdown().await;
                }
            });
            Self { base, requests }
        }

        pub fn requests(&self) -> Vec<Recorded> {
            self.requests.lock().unwrap().clone()
        }
    }

    pub struct FakeCreds {
        pub secrets: Vec<(String, String)>,
    }

    #[async_trait]
    impl CredentialSource for FakeCreds {
        async fn bearer_token(&self, _account: &ConnectedAccount) -> VxResult<String> {
            Ok("test-access-token".into())
        }
        async fn account_secret(&self, account: &ConnectedAccount, key: &str) -> VxResult<String> {
            let want = format!("{key}:{}", account.id);
            self.secrets
                .iter()
                .find(|(k, _)| *k == want)
                .map(|(_, v)| v.clone())
                .ok_or_else(|| VxError::MissingCredential {
                    provider: account.kind.as_str().into(),
                    detail: want,
                })
        }
    }

    pub fn account(kind: CloudAccountKind, profile: AccountProfile) -> ConnectedAccount {
        ConnectedAccount {
            id: Uuid::new_v4(),
            label: format!("{} {}", kind.as_str(), profile.as_str()),
            email: "user@example.com".into(),
            kind,
            profile,
            drive_root_folder_id: None,
            drive_root_folder_name: None,
            calendar_enabled: true,
            drive_enabled: true,
            mail_invite_lookup_enabled: false,
            connected_at: Utc::now(),
        }
    }

    #[test]
    fn same_site_url_blocks_foreign_hosts() {
        let base = url::Url::parse("https://caldav.icloud.com/").unwrap();
        let ok = |b: &url::Url, l: &str, sib: bool| crate::same_site_url(b, l, "t", sib).is_ok();
        assert!(ok(&base, "/123/principal/", false));
        assert!(ok(&base, "https://p42-caldav.icloud.com/x/", true));
        assert!(!ok(&base, "https://p42-caldav.icloud.com/x/", false));
        assert!(!ok(&base, "https://evil.example.com/", true));
        assert!(!ok(&base, "http://caldav.icloud.com/", true));
        let g = url::Url::parse("https://graph.microsoft.com/").unwrap();
        assert!(!ok(&g, "https://graph.microsoft.com.evil.io/", false));
        assert!(!ok(&g, "https://evil.microsoft.com/", false));
        let local = url::Url::parse("http://10.0.0.1:5000/").unwrap();
        assert!(ok(&local, "http://10.0.0.1:5000/next", true));
        assert!(!ok(&local, "http://127.0.0.1:5000/next", true));
        assert!(!ok(&local, "http://10.0.0.1:5001/next", true));
        assert!(ok(&base, "https://caldav.icloud.com:443/x", false));
    }
}

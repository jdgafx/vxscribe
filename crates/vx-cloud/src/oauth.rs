use std::path::Path;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vx_core::{CloudAccountKind, VxError, VxResult, config::OAuthTokenRecord};

const GOOGLE_AUTH: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN: &str = "https://oauth2.googleapis.com/token";
const MS_AUTH: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
const MS_TOKEN: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const MS_ADMIN_CONSENT: &str = "https://login.microsoftonline.com/organizations/v2.0/adminconsent";
const GOOGLE_USERINFO: &str = "https://openidconnect.googleapis.com/v1/userinfo";
const MS_USERINFO: &str = "https://graph.microsoft.com/v1.0/me";
const ZOOM_AUTH: &str = "https://zoom.us/oauth/authorize";
const ZOOM_TOKEN: &str = "https://zoom.us/oauth/token";
const ZOOM_USERINFO: &str = "https://api.zoom.us/v2/users/me";

/// OAuth 2.0 + PKCE endpoints, scopes and provider quirks for one native cloud integration.
#[derive(Clone)]
pub struct OAuthProviderConfig {
    pub kind: CloudAccountKind,
    pub client_id: String,
    /// Google "Desktop app" clients require their (non-confidential) secret at token exchange;
    /// Microsoft public clients must send none.
    pub client_secret: Option<String>,
    pub auth_endpoint: String,
    pub token_endpoint: String,
    /// Returns the signed-in login's email (OIDC userinfo / Graph `/me`).
    pub userinfo_endpoint: String,
    pub scopes: Vec<String>,
    /// Provider-specific authorize params (Google: `access_type=offline`, `prompt=consent`).
    pub extra_auth_params: Vec<(String, String)>,
    /// Host written into the loopback `redirect_uri`. Always `127.0.0.1`: some browsers cannot
    /// resolve `localhost`, and the listener binds 127.0.0.1 anyway.
    pub loopback_host: String,
}

impl std::fmt::Debug for OAuthProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthProviderConfig")
            .field("kind", &self.kind)
            .field("client_id", &self.client_id)
            .field("has_client_secret", &self.client_secret.is_some())
            .field("auth_endpoint", &self.auth_endpoint)
            .field("token_endpoint", &self.token_endpoint)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl OAuthProviderConfig {
    /// Google Workspace / Personal: sign-in, Calendar read, and `drive.file`: Drive access only to
    /// the folders and files VXScribe itself creates (non-sensitive; full `drive` is restricted).
    pub fn google(
        kind: CloudAccountKind,
        client_id: impl Into<String>,
        client_secret: Option<String>,
    ) -> Self {
        Self {
            kind,
            client_id: client_id.into(),
            client_secret,
            auth_endpoint: GOOGLE_AUTH.into(),
            token_endpoint: GOOGLE_TOKEN.into(),
            userinfo_endpoint: GOOGLE_USERINFO.into(),
            scopes: [
                "openid",
                "email",
                "https://www.googleapis.com/auth/calendar.readonly",
                "https://www.googleapis.com/auth/drive.file",
            ]
            .map(String::from)
            .to_vec(),
            extra_auth_params: vec![
                ("access_type".into(), "offline".into()),
                ("prompt".into(), "consent".into()),
            ],
            loopback_host: "127.0.0.1".into(),
        }
    }

    /// Microsoft 365 / Outlook (multi-tenant `common` endpoint, public client, no secret).
    pub fn microsoft365(client_id: impl Into<String>) -> Self {
        Self {
            kind: CloudAccountKind::Microsoft365,
            client_id: client_id.into(),
            client_secret: None,
            auth_endpoint: MS_AUTH.into(),
            token_endpoint: MS_TOKEN.into(),
            userinfo_endpoint: MS_USERINFO.into(),
            scopes: [
                "openid",
                "email",
                "offline_access",
                "User.Read",
                "Calendars.Read",
            ]
            .map(String::from)
            .to_vec(),
            extra_auth_params: vec![("response_mode".into(), "query".into())],
            // Registered as `http://127.0.0.1/callback` (plus the older `http://localhost/callback`).
            loopback_host: "127.0.0.1".into(),
        }
    }

    /// Zoom OAuth 2.0 + PKCE (user identity & scheduled meetings list).
    pub fn zoom(client_id: impl Into<String>, client_secret: Option<String>) -> Self {
        Self {
            kind: CloudAccountKind::Zoom,
            client_id: client_id.into(),
            client_secret,
            auth_endpoint: ZOOM_AUTH.into(),
            token_endpoint: ZOOM_TOKEN.into(),
            userinfo_endpoint: ZOOM_USERINFO.into(),
            scopes: ["user:read:user", "meeting:read:list_meetings"]
                .map(String::from)
                .to_vec(),
            extra_auth_params: Vec::new(),
            loopback_host: "127.0.0.1".into(),
        }
    }

    /// Google client from `GOOGLE_CLIENT_ID` / `GOOGLE_CLIENT_SECRET`.
    pub fn google_from_env(kind: CloudAccountKind) -> VxResult<Self> {
        Ok(Self::google(
            kind,
            env_required("GOOGLE_CLIENT_ID", kind)?,
            std::env::var("GOOGLE_CLIENT_SECRET")
                .ok()
                .filter(|s| !s.is_empty()),
        ))
    }

    /// Google client from an existing downloaded `client_secret*.json` ("installed" or "web").
    pub fn google_from_client_json(kind: CloudAccountKind, path: &Path) -> VxResult<Self> {
        #[derive(Deserialize)]
        struct Inner {
            client_id: String,
            client_secret: Option<String>,
        }
        #[derive(Deserialize)]
        struct File {
            installed: Option<Inner>,
            web: Option<Inner>,
        }
        let file: File = serde_json::from_str(&std::fs::read_to_string(path)?)?;
        let inner = file.installed.or(file.web).ok_or_else(|| {
            VxError::Config(format!("{} has no installed/web client", path.display()))
        })?;
        Ok(Self::google(kind, inner.client_id, inner.client_secret))
    }

    /// Microsoft client from `MS_CLIENT_ID`.
    pub fn microsoft365_from_env() -> VxResult<Self> {
        Ok(Self::microsoft365(env_required(
            "MS_CLIENT_ID",
            CloudAccountKind::Microsoft365,
        )?))
    }

    fn auth_err(&self, detail: impl Into<String>) -> VxError {
        VxError::Auth {
            provider: self.kind.as_str().into(),
            detail: detail.into(),
        }
    }
}

/// Start of the error detail when Microsoft refused because an admin must approve the app.
pub const ADMIN_APPROVAL_NEEDED: &str =
    "Microsoft says an admin of your organisation must approve VXScribe";

/// Microsoft's v2 admin-consent page for this app: an admin of any organisation opens it once to
/// approve VXScribe for everyone there. Scopes are explicit because the registration lists none.
pub fn microsoft_admin_consent_url(config: &OAuthProviderConfig) -> String {
    let scope = config
        .scopes
        .iter()
        .map(|s| match s.as_str() {
            "openid" | "email" | "profile" | "offline_access" => s.clone(),
            graph => format!("https://graph.microsoft.com/{graph}"),
        })
        .collect::<Vec<_>>()
        .join(" ");
    let mut url = url::Url::parse(MS_ADMIN_CONSENT).expect("static url");
    url.query_pairs_mut()
        .append_pair("client_id", &config.client_id)
        .append_pair("scope", &scope)
        .append_pair("redirect_uri", "http://127.0.0.1/callback");
    url.to_string()
}

fn env_required(name: &str, kind: CloudAccountKind) -> VxResult<String> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| VxError::MissingCredential {
            provider: kind.as_str().into(),
            detail: format!("{name} is not set"),
        })
}

/// Generated PKCE S256 verifier, challenge, and CSRF state.
#[derive(Clone)]
pub struct OAuthPkceChallenge {
    pub code_verifier: String,
    pub code_challenge: String,
    pub state: String,
}

impl std::fmt::Debug for OAuthPkceChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthPkceChallenge")
            .field("code_challenge", &self.code_challenge)
            .finish_non_exhaustive()
    }
}

impl OAuthPkceChallenge {
    /// Generate a cryptographically random RFC 7636 S256 PKCE verifier/challenge pair.
    pub fn generate() -> Self {
        let mut verifier_bytes = [0u8; 32];
        let mut state_bytes = [0u8; 24];
        let mut rng = rand::rng();
        rng.fill_bytes(&mut verifier_bytes);
        rng.fill_bytes(&mut state_bytes);

        let code_verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
        let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));
        let state = URL_SAFE_NO_PAD.encode(state_bytes);

        Self {
            code_verifier,
            code_challenge,
            state,
        }
    }
}

/// Whether a loopback redirect carries this sign-in's CSRF `state`. One that does not (missing
/// or wrong, even with an error) is not this sign-in's answer and must not end it.
pub fn callback_state_matches(query: &str, expected_state: &str) -> bool {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "state")
        .is_some_and(|(_, v)| constant_time_eq(v.as_bytes(), expected_state.as_bytes()))
}

/// Validate the loopback redirect query string and return the authorization code.
/// Fails closed on a CSRF `state` mismatch (checked first), provider errors, or a missing code.
pub fn validate_callback(query: &str, expected_state: &str) -> VxResult<String> {
    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_description = None;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            "error_description" => error_description = Some(v.into_owned()),
            _ => {}
        }
    }
    let fail = |detail: String| VxError::Auth {
        provider: "oauth_callback".into(),
        detail,
    };
    let state = state.ok_or_else(|| fail("callback missing state".into()))?;
    if !constant_time_eq(state.as_bytes(), expected_state.as_bytes()) {
        return Err(fail("callback state mismatch (possible CSRF)".into()));
    }
    if let Some(err) = error {
        let desc = error_description.as_deref().unwrap_or_default();
        // AADSTS65001 / 90094 / 90095: the organisation lets only an admin consent. Microsoft then
        // issues no code, so nothing can be connected until an admin approves the app.
        if ["AADSTS65001", "AADSTS90094", "AADSTS90095"]
            .iter()
            .any(|c| desc.contains(c))
        {
            return Err(fail(format!(
                "{ADMIN_APPROVAL_NEEDED} before you can connect. Nothing was connected."
            )));
        }
        return Err(fail(format!(
            "provider returned error `{err}`: {}",
            error_description.unwrap_or_default()
        )));
    }
    code.filter(|c| !c.is_empty())
        .ok_or_else(|| fail("callback missing authorization code".into()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Ephemeral `127.0.0.1:<random port>` listener that receives exactly one OAuth redirect.
pub struct LoopbackListener {
    listener: TcpListener,
    redirect_uri: String,
}

impl LoopbackListener {
    pub async fn bind(redirect_host: &str) -> VxResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://{redirect_host}:{port}/callback"),
        })
    }

    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Wait for this sign-in's `GET /callback?...` and return its code plus the browser tab,
    /// which is answered once the caller knows whether the account was connected.
    /// Unrelated requests (e.g. `/favicon.ico`) get a 404, and callbacks without this sign-in's
    /// `state` a 400; both are ignored. A provider error is answered here and returned.
    pub async fn wait_for_callback(
        self,
        expected_state: &str,
        timeout: Duration,
    ) -> VxResult<(String, CallbackTab)> {
        let accept = async {
            loop {
                let Ok((mut stream, _)) = self.listener.accept().await else {
                    continue;
                };
                // Browsers open speculative idle connections; never let one block or abort us.
                let read_head = async {
                    let mut buf = Vec::with_capacity(2048);
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
                        let n = stream.read(&mut chunk).await?;
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    Ok::<_, std::io::Error>(buf)
                };
                let Ok(Ok(buf)) = tokio::time::timeout(Duration::from_secs(5), read_head).await
                else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf);
                let target = head
                    .lines()
                    .next()
                    .and_then(|l| l.strip_prefix("GET "))
                    .and_then(|l| l.split_whitespace().next())
                    .unwrap_or("");
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                let mut tab = CallbackTab { stream };
                if path != "/callback" {
                    let _ = tab
                        .stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    continue;
                }
                if !callback_state_matches(query, expected_state) {
                    tab.answer(
                        "400 Bad Request",
                        "This is not the sign-in Universal VXScribe is waiting for. Nothing was connected. Return to Universal VXScribe and press Connect again.",
                    )
                    .await;
                    continue;
                }
                return match validate_callback(query, expected_state) {
                    Ok(code) => Ok((code, tab)),
                    Err(err) => {
                        let msg = match &err {
                            VxError::Auth { detail, .. }
                                if detail.starts_with(ADMIN_APPROVAL_NEEDED) =>
                            {
                                "Microsoft says an admin of your organisation must approve VXScribe before you can connect. Nothing was connected. Go back to Universal VXScribe for the link to send your admin."
                            }
                            _ => {
                                "Sign-in did not finish. Nothing was connected. Return to Universal VXScribe to see why and try again."
                            }
                        };
                        let status = if msg.starts_with("Microsoft") {
                            "403 Forbidden"
                        } else {
                            "400 Bad Request"
                        };
                        tab.answer(status, msg).await;
                        Err(err)
                    }
                };
            }
        };
        tokio::time::timeout(timeout, accept)
            .await
            .map_err(|_| VxError::Auth {
                provider: "oauth_callback".into(),
                detail: "timed out waiting for browser sign-in".into(),
            })?
    }
}

/// The browser tab that came back from consent, still waiting for its page.
pub struct CallbackTab {
    stream: tokio::net::TcpStream,
}

impl CallbackTab {
    /// Tell the tab how the sign-in ended: `true` once the account is saved.
    pub async fn finish(mut self, connected: bool) {
        if connected {
            self.answer(
                "200 OK",
                "Connected to Universal VXScribe. You can close this tab.",
            )
            .await;
        } else {
            self.answer(
                "500 Internal Server Error",
                "You signed in, but Universal VXScribe could not finish connecting. Nothing was connected. Return to Universal VXScribe to see why and try again.",
            )
            .await;
        }
    }

    async fn answer(&mut self, status: &str, msg: &str) {
        let page =
            format!("<!doctype html><meta charset=utf-8><title>VXScribe</title><p>{msg}</p>");
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        );
        let _ = self.stream.write_all(resp.as_bytes()).await;
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    token_type: Option<String>,
    expires_in: Option<i64>,
    scope: Option<String>,
}

#[derive(Deserialize)]
struct TokenError {
    error: String,
    error_description: Option<String>,
}

/// Who signed in: see [`OAuthPkceFlow::account_identity`].
#[derive(Debug, Clone)]
pub struct AccountIdentity {
    pub email: String,
    pub subject: Option<String>,
}

/// Native OAuth 2.0 + PKCE loopback flow: authorize URL, browser callback, token exchange, refresh.
pub struct OAuthPkceFlow {
    client: reqwest::Client,
}

impl OAuthPkceFlow {
    pub fn new() -> Self {
        Self {
            client: crate::http_client(),
        }
    }

    pub fn build_authorize_url(
        &self,
        config: &OAuthProviderConfig,
        redirect_uri: &str,
        pkce: &OAuthPkceChallenge,
    ) -> VxResult<url::Url> {
        let mut auth_url = url::Url::parse(&config.auth_endpoint)
            .map_err(|e| config.auth_err(format!("invalid auth endpoint: {e}")))?;
        {
            let mut q = auth_url.query_pairs_mut();
            q.append_pair("client_id", &config.client_id)
                .append_pair("redirect_uri", redirect_uri)
                .append_pair("response_type", "code")
                .append_pair("scope", &config.scopes.join(" "))
                .append_pair("code_challenge", &pkce.code_challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("state", &pkce.state);
            for (k, v) in &config.extra_auth_params {
                q.append_pair(k, v);
            }
        }
        Ok(auth_url)
    }

    /// Full interactive sign-in: bind loopback, hand the authorize URL to `open_browser`
    /// (the app decides how to open it), wait up to 5 minutes, then exchange the code.
    pub async fn authorize(
        &self,
        config: &OAuthProviderConfig,
        open_browser: impl FnOnce(&url::Url) -> VxResult<()>,
    ) -> VxResult<OAuthTokenRecord> {
        let listener = LoopbackListener::bind(&config.loopback_host).await?;
        let redirect_uri = listener.redirect_uri().to_owned();
        let pkce = OAuthPkceChallenge::generate();
        open_browser(&self.build_authorize_url(config, &redirect_uri, &pkce)?)?;
        let (code, tab) = listener
            .wait_for_callback(&pkce.state, Duration::from_secs(300))
            .await?;
        let token = self
            .exchange_code(config, &redirect_uri, &code, &pkce.code_verifier)
            .await;
        tab.finish(token.is_ok()).await;
        token
    }

    pub async fn exchange_code(
        &self,
        config: &OAuthProviderConfig,
        redirect_uri: &str,
        code: &str,
        code_verifier: &str,
    ) -> VxResult<OAuthTokenRecord> {
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", config.client_id.as_str()),
            ("code_verifier", code_verifier),
        ];
        if let Some(secret) = &config.client_secret {
            form.push(("client_secret", secret));
        }
        let tok = self.post_token(config, &form).await?;
        if tok.refresh_token.is_none() {
            tracing::warn!(
                provider = config.kind.as_str(),
                "token exchange returned no refresh token; user will need to sign in again on expiry"
            );
        }
        Ok(to_record(config, tok, None))
    }

    /// Renew an access token. Keeps the previous refresh token when the provider does not rotate
    /// it (Google); stores the rotated one when it does (Microsoft).
    pub async fn refresh_token(
        &self,
        config: &OAuthProviderConfig,
        refresh_token: &str,
    ) -> VxResult<OAuthTokenRecord> {
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", config.client_id.as_str()),
        ];
        if let Some(secret) = &config.client_secret {
            form.push(("client_secret", secret));
        }
        let tok = self.post_token(config, &form).await?;
        Ok(to_record(config, tok, Some(refresh_token)))
    }

    /// The login that just signed in: its email (Google `email`, Graph `mail` or UPN) and the
    /// provider's stable id for it (Google `sub`, Graph `id`), which tells apart two logins that
    /// report the same email (e.g. a personal and a work Microsoft account).
    pub async fn account_identity(
        &self,
        config: &OAuthProviderConfig,
        access_token: &str,
    ) -> VxResult<AccountIdentity> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Me {
            sub: Option<String>,
            id: Option<String>,
            email: Option<String>,
            mail: Option<String>,
            user_principal_name: Option<String>,
        }
        let resp = self
            .client
            .get(&config.userinfo_endpoint)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|e| config.auth_err(e.without_url().to_string()))?;
        if !resp.status().is_success() {
            return Err(config.auth_err(format!("userinfo HTTP {}", resp.status())));
        }
        let me: Me = resp
            .json()
            .await
            .map_err(|_| config.auth_err("userinfo returned malformed JSON"))?;
        let email = me
            .email
            .or(me.mail)
            .or(me.user_principal_name)
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| e.contains('@'))
            .ok_or_else(|| config.auth_err("userinfo returned no email"))?;
        let subject = me.sub.or(me.id).filter(|s| !s.trim().is_empty());
        Ok(AccountIdentity { email, subject })
    }

    async fn post_token(
        &self,
        config: &OAuthProviderConfig,
        form: &[(&str, &str)],
    ) -> VxResult<TokenResponse> {
        let resp = self
            .client
            .post(&config.token_endpoint)
            .header("Accept", "application/json")
            .form(form)
            .send()
            .await
            .map_err(|e| config.auth_err(e.without_url().to_string()))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| config.auth_err(e.without_url().to_string()))?;
        if !status.is_success() {
            // Only the OAuth error code/description are surfaced; never the raw body.
            return Err(match serde_json::from_str::<TokenError>(&body) {
                Ok(e) => config.auth_err(format!(
                    "token endpoint HTTP {status}: {} {}",
                    e.error,
                    e.error_description.unwrap_or_default()
                )),
                Err(_) => config.auth_err(format!("token endpoint HTTP {status}")),
            });
        }
        serde_json::from_str(&body)
            .map_err(|_| config.auth_err("token endpoint returned malformed JSON"))
    }
}

fn to_record(
    config: &OAuthProviderConfig,
    tok: TokenResponse,
    previous_refresh: Option<&str>,
) -> OAuthTokenRecord {
    OAuthTokenRecord {
        access_token: tok.access_token,
        refresh_token: tok
            .refresh_token
            .or_else(|| previous_refresh.map(str::to_owned)),
        token_type: tok.token_type.unwrap_or_else(|| "Bearer".into()),
        scope: tok.scope,
        expires_at: tok
            .expires_in
            .map(|s| Utc::now() + chrono::Duration::seconds(s)),
        client_id: Some(config.client_id.clone()),
    }
}

impl Default for OAuthPkceFlow {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MockServer, json};

    fn form_of(body: &str) -> Vec<(String, String)> {
        url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect()
    }

    /// Wait for the sign-in's code and tell the tab it connected.
    async fn code_of(
        listener: LoopbackListener,
        state: &'static str,
        timeout: Duration,
    ) -> VxResult<String> {
        let (code, tab) = listener.wait_for_callback(state, timeout).await?;
        tab.finish(true).await;
        Ok(code)
    }

    fn get<'a>(pairs: &'a [(String, String)], k: &str) -> Option<&'a str> {
        pairs.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
    }

    #[test]
    fn pkce_challenge_is_s256_of_verifier() {
        let p = OAuthPkceChallenge::generate();
        assert_eq!(p.code_verifier.len(), 43);
        assert_eq!(
            p.code_challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(p.code_verifier.as_bytes()))
        );
        assert_ne!(p.state, OAuthPkceChallenge::generate().state);
        assert!(!format!("{p:?}").contains(&p.code_verifier));
    }

    #[test]
    fn authorize_url_has_pkce_and_provider_params() {
        let flow = OAuthPkceFlow::new();
        let pkce = OAuthPkceChallenge::generate();
        let g = OAuthProviderConfig::google(
            CloudAccountKind::GoogleWorkspace,
            "gid",
            Some("gsecret".into()),
        );
        let url = flow
            .build_authorize_url(&g, "http://127.0.0.1:5555/callback", &pkce)
            .unwrap();
        let q: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        assert_eq!(get(&q, "code_challenge_method"), Some("S256"));
        assert_eq!(
            get(&q, "code_challenge"),
            Some(pkce.code_challenge.as_str())
        );
        assert_eq!(get(&q, "access_type"), Some("offline"));
        assert_eq!(get(&q, "prompt"), Some("consent"));
        assert_eq!(
            get(&q, "redirect_uri"),
            Some("http://127.0.0.1:5555/callback")
        );
        assert!(get(&q, "scope").unwrap().contains("auth/drive.file"));
        assert!(!url.as_str().contains("gsecret"));
        assert!(!format!("{g:?}").contains("gsecret"));

        let ms = OAuthProviderConfig::microsoft365("mid");
        let url = flow
            .build_authorize_url(&ms, "http://localhost:1/callback", &pkce)
            .unwrap();
        let q: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        assert!(get(&q, "scope").unwrap().contains("offline_access"));
        assert_eq!(get(&q, "response_mode"), Some("query"));
        assert_eq!(get(&q, "access_type"), None);
    }

    /// Google is asked for sign-in, calendar read and `drive.file` only: never the restricted
    /// full `drive` scope. Whole scope tokens are compared (`drive` is a prefix of `drive.file`).
    #[test]
    fn google_asks_for_sign_in_calendar_read_and_app_created_drive_files_only() {
        let g = OAuthProviderConfig::google(CloudAccountKind::GooglePersonal, "id", None);
        let url = OAuthPkceFlow::new()
            .build_authorize_url(
                &g,
                "http://127.0.0.1:1/callback",
                &OAuthPkceChallenge::generate(),
            )
            .unwrap();
        let q: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        let mut scopes: Vec<&str> = get(&q, "scope").unwrap().split_whitespace().collect();
        scopes.sort();
        assert_eq!(
            scopes,
            [
                "email",
                "https://www.googleapis.com/auth/calendar.readonly",
                "https://www.googleapis.com/auth/drive.file",
                "openid",
            ]
        );
    }

    /// The address Microsoft sends people back to is an IP literal, so a browser that cannot
    /// resolve `localhost` still reaches VXScribe.
    #[tokio::test]
    async fn microsoft_sends_people_back_to_127_0_0_1() {
        let ms = OAuthProviderConfig::microsoft365("id");
        let listener = LoopbackListener::bind(&ms.loopback_host).await.unwrap();
        assert!(
            listener.redirect_uri().starts_with("http://127.0.0.1:"),
            "{}",
            listener.redirect_uri()
        );
        assert!(listener.redirect_uri().ends_with("/callback"));
    }

    /// When the person's organisation lets only an admin consent, Microsoft issues no code. The
    /// tab says so plainly and that nothing was connected, and the error says the same.
    #[tokio::test]
    async fn microsoft_admin_approval_refusal_is_explained_and_connects_nothing() {
        let listener = LoopbackListener::bind("127.0.0.1").await.unwrap();
        let redirect = listener.redirect_uri().to_owned();
        let waiter = tokio::spawn(code_of(listener, "st", Duration::from_secs(5)));
        let page = reqwest::get(format!(
            "{redirect}?error=access_denied&error_description=AADSTS90094%3a+Admin+consent+is+required.&state=st"
        ))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
        assert!(
            page.contains("an admin of your organisation must approve VXScribe"),
            "{page}"
        );
        assert!(page.contains("Nothing was connected"), "{page}");
        let err = waiter.await.unwrap().unwrap_err().to_string();
        assert!(
            err.contains("an admin of your organisation must approve VXScribe"),
            "{err}"
        );
        // A plain "no" from someone who could have said yes is not an admin problem.
        let declined = validate_callback(
            "error=access_denied&error_description=AADSTS65004&state=s",
            "s",
        )
        .unwrap_err()
        .to_string();
        assert!(!declined.contains("admin"), "{declined}");
    }

    #[test]
    fn callback_validation_fails_closed() {
        assert_eq!(validate_callback("code=abc&state=s1", "s1").unwrap(), "abc");
        assert!(validate_callback("code=abc&state=s2", "s1").is_err());
        assert!(validate_callback("code=abc", "s1").is_err());
        assert!(validate_callback("state=s1", "s1").is_err());
        assert!(validate_callback("code=&state=s1", "s1").is_err());
        let err = validate_callback("error=access_denied&state=s1", "s1").unwrap_err();
        assert!(err.to_string().contains("access_denied"));
    }

    #[tokio::test]
    async fn loopback_listener_ignores_noise_and_returns_code() {
        let listener = LoopbackListener::bind("127.0.0.1").await.unwrap();
        let redirect = listener.redirect_uri().to_owned();
        let base = redirect.trim_end_matches("/callback").to_owned();
        let waiter = tokio::spawn(code_of(listener, "st", Duration::from_secs(5)));
        let client = reqwest::Client::new();
        let r = client
            .get(format!("{base}/favicon.ico"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
        let r = client
            .get(format!("{redirect}?code=the-code&state=st"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(waiter.await.unwrap().unwrap(), "the-code");
    }

    #[tokio::test]
    async fn loopback_listener_survives_idle_preconnect() {
        let listener = LoopbackListener::bind("127.0.0.1").await.unwrap();
        let redirect = listener.redirect_uri().to_owned();
        let addr = redirect
            .trim_start_matches("http://")
            .trim_end_matches("/callback")
            .to_owned();
        let waiter = tokio::spawn(code_of(listener, "st", Duration::from_secs(20)));
        let _idle = tokio::net::TcpStream::connect(&addr).await.unwrap();
        drop(tokio::net::TcpStream::connect(&addr).await.unwrap()); // reset/empty connection
        let r = reqwest::get(format!("{redirect}?code=ok&state=st"))
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(waiter.await.unwrap().unwrap(), "ok");
    }

    /// A callback without this sign-in's `state` (missing or wrong; with a code or an error)
    /// is refused and does not end the sign-in: the real one can still come back.
    #[tokio::test]
    async fn a_callback_without_this_sign_ins_state_is_refused_and_the_sign_in_keeps_waiting() {
        let listener = LoopbackListener::bind("127.0.0.1").await.unwrap();
        let redirect = listener.redirect_uri().to_owned();
        let waiter = tokio::spawn(code_of(listener, "st", Duration::from_secs(5)));
        for q in [
            "error=access_denied",
            "error=access_denied&state=evil",
            "code=x&state=evil",
            "code=x",
        ] {
            let r = reqwest::get(format!("{redirect}?{q}")).await.unwrap();
            assert_eq!(r.status(), 400, "{q}");
        }
        let r = reqwest::get(format!("{redirect}?code=ok&state=st"))
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(waiter.await.unwrap().unwrap(), "ok");
    }

    #[tokio::test]
    async fn exchange_sends_verifier_and_google_secret() {
        let server = MockServer::start(|_| {
            vec![json(
                200,
                r#"{"access_token":"at","refresh_token":"rt","token_type":"Bearer","expires_in":3599,"scope":"email"}"#,
            )]
        })
        .await;
        let mut g =
            OAuthProviderConfig::google(CloudAccountKind::GooglePersonal, "gid", Some("gs".into()));
        g.token_endpoint = format!("{}/token", server.base);
        let rec = OAuthPkceFlow::new()
            .exchange_code(&g, "http://127.0.0.1:9/callback", "c0de", "verif")
            .await
            .unwrap();
        assert_eq!(rec.access_token, "at");
        assert_eq!(rec.refresh_token.as_deref(), Some("rt"));
        assert!(rec.expires_at.unwrap() > Utc::now());
        let req = &server.requests()[0];
        assert_eq!(req.method, "POST");
        let f = form_of(&req.body_str());
        assert_eq!(get(&f, "grant_type"), Some("authorization_code"));
        assert_eq!(get(&f, "code_verifier"), Some("verif"));
        assert_eq!(get(&f, "client_secret"), Some("gs"));
        assert!(!format!("{rec:?}").contains("at\""));
    }

    #[tokio::test]
    async fn account_identity_reads_google_email_and_graph_upn_with_their_ids() {
        let server = MockServer::start(|_| {
            vec![
                json(200, r#"{"sub":"1","email":"Someone@Example.com"}"#),
                json(
                    200,
                    r#"{"id":"m-2","mail":null,"userPrincipalName":"someone@contoso.example"}"#,
                ),
                json(200, r#"{"sub":"1"}"#),
            ]
        })
        .await;
        let flow = OAuthPkceFlow::new();
        let mut g = OAuthProviderConfig::google(CloudAccountKind::GooglePersonal, "gid", None);
        g.userinfo_endpoint = format!("{}/userinfo", server.base);
        let g_id = flow.account_identity(&g, "at").await.unwrap();
        assert_eq!(g_id.email, "someone@example.com");
        assert_eq!(g_id.subject.as_deref(), Some("1"));
        let mut m = OAuthProviderConfig::microsoft365("mid");
        m.userinfo_endpoint = format!("{}/me", server.base);
        let m_id = flow.account_identity(&m, "at").await.unwrap();
        assert_eq!(m_id.email, "someone@contoso.example");
        assert_eq!(m_id.subject.as_deref(), Some("m-2"));
        assert!(
            flow.account_identity(&g, "at").await.is_err(),
            "no email -> error"
        );
        assert_eq!(
            server.requests()[0].header("authorization"),
            Some("Bearer at")
        );
    }

    #[tokio::test]
    async fn microsoft_refresh_rotates_token_and_sends_no_secret() {
        let server = MockServer::start(|_| {
            vec![json(
                200,
                r#"{"access_token":"at2","refresh_token":"rt2","expires_in":3600}"#,
            )]
        })
        .await;
        let mut ms = OAuthProviderConfig::microsoft365("mid");
        ms.token_endpoint = format!("{}/token", server.base);
        let rec = OAuthPkceFlow::new()
            .refresh_token(&ms, "rt1")
            .await
            .unwrap();
        assert_eq!(rec.refresh_token.as_deref(), Some("rt2"));
        let f = form_of(&server.requests()[0].body_str());
        assert_eq!(get(&f, "grant_type"), Some("refresh_token"));
        assert_eq!(get(&f, "client_secret"), None);
    }

    #[tokio::test]
    async fn token_error_surfaces_code_only() {
        let server = MockServer::start(|_| {
            vec![json(400, r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#)]
        })
        .await;
        let mut g = OAuthProviderConfig::google(CloudAccountKind::GooglePersonal, "gid", None);
        g.token_endpoint = format!("{}/token", server.base);
        let err = OAuthPkceFlow::new()
            .refresh_token(&g, "secret-rt")
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid_grant"));
        assert!(!msg.contains("secret-rt"));
    }
}

//! "Connect Google / Microsoft": the UI asks for an authorize URL, the user consents in their
//! browser, and the PKCE loopback callback stores the token in `secrets.json` keyed by the new
//! account's UUID (what `vx_cloud::SecretStoreCredentials` reads). Tokens never leave the daemon.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use uuid::Uuid;
use vx_cloud::{LoopbackListener, OAuthPkceChallenge, OAuthPkceFlow, OAuthProviderConfig};
use vx_core::{AccountProfile, CloudAccountKind, ConnectedAccount, SecretStore, VxError, VxResult};

use crate::server::AppState;

/// The consent tab may sit unattended for a while; clicking Connect again starts a fresh flow.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(12 * 60 * 60);

/// Serializes load -> modify -> save of `secrets.json` across concurrent sign-ins.
pub(crate) static SECRETS_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Application (client) ID of VXScribe's Microsoft Entra app "Universal VXScribe": a public
/// client (no secret), any organization + personal accounts, redirects `http://127.0.0.1/callback`
/// (what this app sends) and `http://localhost/callback` (older builds).
/// A public identifier, so it lives in the source.
pub const MICROSOFT_CLIENT_ID: &str = "35a9fd5f-7806-4e5a-8b5c-26192e37771d";

/// Sign-in apps built into this binary; Settings › Sign-in apps (or the environment) override
/// them. Google's values come from the build environment, never from the repository:
/// `VXSCRIBE_GOOGLE_CLIENT_ID` / `VXSCRIBE_GOOGLE_CLIENT_SECRET` (see ARCHITECTURE.md).
#[derive(Debug, Clone, Copy, Default)]
pub struct BuiltinClients {
    pub google_client_id: Option<&'static str>,
    pub google_client_secret: Option<&'static str>,
    pub microsoft_client_id: Option<&'static str>,
}

impl BuiltinClients {
    pub const COMPILED: Self = Self {
        google_client_id: option_env!("VXSCRIBE_GOOGLE_CLIENT_ID"),
        google_client_secret: option_env!("VXSCRIBE_GOOGLE_CLIENT_SECRET"),
        microsoft_client_id: Some(MICROSOFT_CLIENT_ID),
    };

    /// The built-in value for a sign-in app setting name (`GOOGLE_CLIENT_ID`, ...), if any.
    pub fn get(&self, name: &str) -> Option<&'static str> {
        match name {
            "GOOGLE_CLIENT_ID" => self.google_client_id,
            "GOOGLE_CLIENT_SECRET" => self.google_client_secret,
            "MS_CLIENT_ID" => self.microsoft_client_id,
            _ => None,
        }
        .map(str::trim)
        .filter(|v| !v.is_empty())
    }
}

/// OAuth client for `provider` ("google" | "microsoft"): the one saved in `secrets.json`
/// (read at request time, so a client saved after start works), then the process env, then
/// the one built into this binary.
pub fn provider_config(provider: &str, state: &AppState) -> VxResult<OAuthProviderConfig> {
    let store = SecretStore::load(&state.paths)?;
    let get = |name: &str| {
        store
            .get_api_key(name)
            .map(str::to_owned)
            .or_else(|| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
    };
    let builtin = |name: &str| state.oauth_builtin.get(name).map(str::to_owned);
    let missing = |label: &str, parts: &str| VxError::MissingCredential {
        provider: provider.into(),
        detail: format!(
            "This copy of VXScribe was built without a {label} sign-in app, so Connect {label} \
             cannot start. Add one ({parts}) in Settings › Advanced › Sign-in apps, then connect again."
        ),
    };
    match provider {
        "google" => {
            // A saved client brings its own secret; the built-in secret pairs only with the
            // built-in ID.
            let (id, secret) = match get("GOOGLE_CLIENT_ID") {
                Some(id) => (id, get("GOOGLE_CLIENT_SECRET")),
                None => (
                    builtin("GOOGLE_CLIENT_ID")
                        .ok_or_else(|| missing("Google", "Client ID and Client secret"))?,
                    builtin("GOOGLE_CLIENT_SECRET"),
                ),
            };
            Ok(OAuthProviderConfig::google(
                CloudAccountKind::GooglePersonal, // refined from the email once signed in
                id,
                secret,
            ))
        }
        "microsoft" => Ok(OAuthProviderConfig::microsoft365(
            get("MS_CLIENT_ID")
                .or_else(|| builtin("MS_CLIENT_ID"))
                .ok_or_else(|| missing("Microsoft", "Client ID"))?,
        )),
        "zoom" => {
            let id = get("ZOOM_CLIENT_ID")
                .ok_or_else(|| missing("Zoom", "Client ID and Client secret"))?;
            let secret = get("ZOOM_CLIENT_SECRET");
            Ok(OAuthProviderConfig::zoom(id, secret))
        }
        other => Err(VxError::InvalidInput(format!(
            "unknown provider {other:?}; expected google, microsoft, or zoom"
        ))),
    }
}

/// Bind the loopback callback, return the authorize URL, and finish the sign-in in the
/// background once the browser comes back. A sign-in still waiting is replaced: its return
/// address stops listening.
pub async fn begin_connect(state: Arc<AppState>, config: OAuthProviderConfig) -> VxResult<String> {
    let listener = LoopbackListener::bind(&config.loopback_host).await?;
    let redirect_uri = listener.redirect_uri().to_owned();
    let pkce = OAuthPkceChallenge::generate();
    let flow = OAuthPkceFlow::new();
    let auth_url = flow
        .build_authorize_url(&config, &redirect_uri, &pkce)?
        .to_string();
    set_sign_in_problem(&state, None);
    let provider = provider_label(config.kind);
    let mut pending = state
        .sign_in_pending
        .lock()
        .map_err(|_| VxError::Config("sign-in lock poisoned".into()))?;
    if let Some((_, previous)) = pending.take() {
        previous.abort();
    }
    let task_state = state.clone();
    let task = tokio::spawn(async move {
        let state = task_state;
        let result = finish_connect(&state, &flow, &config, listener, &redirect_uri, &pkce).await;
        // Only this sign-in's own entry: a newer one may have replaced it meanwhile.
        if let Ok(mut pending) = state.sign_in_pending.lock()
            && pending.as_ref().map(|(_, h)| h.id()) == tokio::task::try_id()
        {
            *pending = None;
        }
        match result {
            Ok(acct) => {
                tracing::info!(provider, account_id = %acct.id, kind = acct.kind.as_str(), "account connected")
            }
            Err(err) => {
                tracing::warn!(provider, error = %err, "account sign-in did not complete");
                set_sign_in_problem(&state, Some(sign_in_problem(&config, &err)));
            }
        }
    });
    *pending = Some((provider.to_ascii_lowercase(), task.abort_handle()));
    Ok(auth_url)
}

/// Stop the sign-in still waiting, if any (its tab can no longer connect anything).
pub fn cancel_connect(state: &AppState) {
    if let Ok(mut pending) = state.sign_in_pending.lock()
        && let Some((_, task)) = pending.take()
    {
        task.abort();
        tracing::info!("account sign-in cancelled");
    }
}

/// What `GET /api/accounts/connect` shows: the provider still waiting (`google` |
/// `microsoft`), and why the last sign-in did not connect.
pub fn sign_in_status(state: &AppState) -> serde_json::Value {
    let pending = state
        .sign_in_pending
        .lock()
        .ok()
        .and_then(|p| p.as_ref().map(|(provider, _)| provider.clone()));
    let problem = state
        .sign_in_problem
        .lock()
        .map(|p| p.clone())
        .unwrap_or_default();
    serde_json::json!({ "pending": pending, "problem": problem })
}

fn provider_label(kind: CloudAccountKind) -> &'static str {
    match kind {
        CloudAccountKind::Microsoft365 => "Microsoft",
        CloudAccountKind::Zoom => "Zoom",
        _ => "Google",
    }
}

/// The plain sentence the account panel shows for a sign-in that ended without connecting.
fn sign_in_problem(config: &OAuthProviderConfig, err: &VxError) -> serde_json::Value {
    let provider = provider_label(config.kind);
    let detail = match err {
        VxError::Auth { detail, .. } => detail.as_str(),
        _ => "",
    };
    if detail.starts_with(vx_cloud::oauth::ADMIN_APPROVAL_NEEDED) {
        return serde_json::json!({
            "message": format!("{detail} Send this link to an admin of your organisation. After they approve, their browser may show a page that does not load; that is expected. Then press Connect Microsoft again."),
            "admin_link": vx_cloud::oauth::microsoft_admin_consent_url(config),
        });
    }
    let message = if detail.starts_with("provider returned error `access_denied`") {
        format!("You did not allow VXScribe at {provider}. Nothing was connected.")
    } else if detail.starts_with("provider returned error") {
        format!(
            "{provider} did not sign you in ({detail}). Nothing was connected. Press Connect {provider} to try again."
        )
    } else {
        format!(
            "VXScribe could not finish connecting your {provider} account: {err}. Nothing was connected. Press Connect {provider} to try again."
        )
    };
    serde_json::json!({ "message": message })
}

fn set_sign_in_problem(state: &AppState, problem: Option<serde_json::Value>) {
    if let Ok(mut slot) = state.sign_in_problem.lock() {
        *slot = problem;
    }
}

async fn finish_connect(
    state: &AppState,
    flow: &OAuthPkceFlow,
    config: &OAuthProviderConfig,
    listener: LoopbackListener,
    redirect_uri: &str,
    pkce: &OAuthPkceChallenge,
) -> VxResult<ConnectedAccount> {
    let (code, tab) = listener
        .wait_for_callback(&pkce.state, CONNECT_TIMEOUT)
        .await?;
    // The tab learns the outcome only once the account is saved.
    let result = save_account(state, flow, config, redirect_uri, &code, pkce).await;
    if result.is_ok() {
        crate::settings::wake_waiting(state);
    }
    tab.finish(result.is_ok()).await;
    result
}

async fn save_account(
    state: &AppState,
    flow: &OAuthPkceFlow,
    config: &OAuthProviderConfig,
    redirect_uri: &str,
    code: &str,
    pkce: &OAuthPkceChallenge,
) -> VxResult<ConnectedAccount> {
    let token = flow
        .exchange_code(config, redirect_uri, code, &pkce.code_verifier)
        .await?;
    let who = flow.account_identity(config, &token.access_token).await?;
    let email = who.email;
    let domain = email.rsplit('@').next().unwrap_or_default().to_owned();
    let kind = match config.kind {
        CloudAccountKind::Microsoft365 => CloudAccountKind::Microsoft365,
        CloudAccountKind::Zoom => CloudAccountKind::Zoom,
        _ if matches!(domain.as_str(), "gmail.com" | "googlemail.com") => {
            CloudAccountKind::GooglePersonal
        }
        _ => CloudAccountKind::GoogleWorkspace,
    };
    let work = state
        .config
        .read()
        .map_err(|_| VxError::Config("config lock poisoned".into()))?
        .work_domains
        .iter()
        .any(|d| d.eq_ignore_ascii_case(&domain));
    // Reconnecting the same login replaces its token instead of adding a duplicate account.
    // The same login is the same provider id; rows without one (older builds) match by email.
    let subjects = state.db.account_subjects()?;
    let existing = state.db.list_accounts()?.into_iter().find(|a| {
        a.kind == kind
            && match (subjects.get(&a.id), &who.subject) {
                (Some(known), Some(new)) => known == new,
                _ => a.email.eq_ignore_ascii_case(&email),
            }
    });
    let new_profile = if work {
        AccountProfile::Work
    } else {
        AccountProfile::Personal
    };
    // A reconnect keeps what the person chose for this account in the account list.
    let account = match existing {
        Some(prev) => ConnectedAccount {
            connected_at: Utc::now(),
            ..prev
        },
        None => ConnectedAccount {
            id: Uuid::new_v4(),
            label: email.clone(),
            email,
            kind,
            profile: new_profile,
            drive_root_folder_id: None,
            drive_root_folder_name: None,
            calendar_enabled: true,
            drive_enabled: matches!(
                kind,
                CloudAccountKind::GooglePersonal | CloudAccountKind::GoogleWorkspace
            ),
            mail_invite_lookup_enabled: false,
            connected_at: Utc::now(),
        },
    };
    {
        let _guard = SECRETS_WRITE.lock().await;
        let mut store = SecretStore::load(&state.paths)?;
        store.set_oauth_token(account.id.to_string(), token);
        store.save(&state.paths)?;
        if let Ok(mut snapshot) = state.secrets.write() {
            *snapshot = store;
        }
    }
    state.db.upsert_account(&account)?;
    if let Some(subject) = &who.subject {
        state.db.set_account_subject(account.id, subject)?;
    }
    Ok(account)
}

/// Forget an account on this computer: its OAuth token, then its row, so a failure part-way
/// leaves the account listed and Remove can simply be pressed again. The provider-side grant
/// stays until the person withdraws it there; the returned note says where.
pub async fn remove_account(state: &AppState, id: Uuid) -> VxResult<String> {
    let account = state
        .db
        .list_accounts()?
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| VxError::NotFound(format!("account {id}")))?;
    {
        let _guard = SECRETS_WRITE.lock().await;
        let mut store = SecretStore::load(&state.paths)?;
        store.remove_oauth_token(&id.to_string());
        store.save(&state.paths)?;
        if let Ok(mut snapshot) = state.secrets.write() {
            *snapshot = store;
        }
    }
    state.db.delete_account(id)?;
    Ok(match account.kind {
        CloudAccountKind::Microsoft365 => format!(
            "Removed {} from VXScribe on this computer. Microsoft still lists VXScribe as allowed until you remove it from that account's app permissions.",
            account.email
        ),
        CloudAccountKind::Zoom => format!(
            "Removed {} from VXScribe on this computer. You can revoke VX Scribe anytime in your Zoom App Marketplace settings.",
            account.email
        ),
        CloudAccountKind::AppleIcloudCaldav | CloudAccountKind::GenericIcsFeed => {
            format!("Removed {} from VXScribe on this computer.", account.email)
        }
        _ => format!(
            "Removed {} from VXScribe on this computer. Google still lists VXScribe as allowed until you remove it at https://myaccount.google.com/connections",
            account.email
        ),
    })
}

/// Connect an Apple iCloud / CalDAV calendar after verifying credentials live.
pub async fn connect_caldav(
    state: &AppState,
    email: &str,
    password: &str,
    caldav_url: Option<&str>,
) -> VxResult<ConnectedAccount> {
    let email = email.trim().to_ascii_lowercase();
    if !email.contains('@') || password.trim().is_empty() {
        return Err(VxError::InvalidInput(
            "Apple ID email and app-specific password are required".into(),
        ));
    }
    vx_cloud::calendar::verify_caldav_credentials(&email, password.trim(), caldav_url).await?;

    let existing = state
        .db
        .list_accounts()?
        .into_iter()
        .find(|a| a.kind == CloudAccountKind::AppleIcloudCaldav && a.email.eq_ignore_ascii_case(&email));
    let account = match existing {
        Some(prev) => ConnectedAccount {
            connected_at: Utc::now(),
            calendar_enabled: true,
            ..prev
        },
        None => ConnectedAccount {
            id: Uuid::new_v4(),
            label: email.clone(),
            email: email.clone(),
            kind: CloudAccountKind::AppleIcloudCaldav,
            profile: AccountProfile::Personal,
            drive_root_folder_id: None,
            drive_root_folder_name: None,
            calendar_enabled: true,
            drive_enabled: false,
            mail_invite_lookup_enabled: false,
            connected_at: Utc::now(),
        },
    };
    {
        let _guard = SECRETS_WRITE.lock().await;
        let mut store = SecretStore::load(&state.paths)?;
        store.set_api_key(
            format!("{}:{}", vx_cloud::CALDAV_PASSWORD_KEY, account.id),
            password.trim().to_owned(),
        );
        if let Some(url) = caldav_url.map(str::trim).filter(|s| !s.is_empty()) {
            store.set_api_key(
                format!("{}:{}", vx_cloud::CALDAV_URL_KEY, account.id),
                url.to_owned(),
            );
        }
        store.save(&state.paths)?;
        if let Ok(mut snapshot) = state.secrets.write() {
            *snapshot = store;
        }
    }
    state.db.upsert_account(&account)?;
    Ok(account)
}

/// Connect a generic `.ics` calendar feed after verifying it resolves to a valid VCALENDAR feed.
pub async fn connect_ics(
    state: &AppState,
    label: Option<&str>,
    feed_url: &str,
) -> VxResult<ConnectedAccount> {
    let feed_url = feed_url.trim();
    if feed_url.is_empty() {
        return Err(VxError::InvalidInput("ICS calendar feed URL is required".into()));
    }
    let host = vx_cloud::calendar::verify_ics_url(feed_url).await?;

    let display = label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or(host);
    let account = ConnectedAccount {
        id: Uuid::new_v4(),
        label: display.clone(),
        email: display,
        kind: CloudAccountKind::GenericIcsFeed,
        profile: AccountProfile::Personal,
        drive_root_folder_id: None,
        drive_root_folder_name: None,
        calendar_enabled: true,
        drive_enabled: false,
        mail_invite_lookup_enabled: false,
        connected_at: Utc::now(),
    };
    {
        let _guard = SECRETS_WRITE.lock().await;
        let mut store = SecretStore::load(&state.paths)?;
        store.set_api_key(
            format!("{}:{}", vx_cloud::ICS_URL_KEY, account.id),
            feed_url.to_owned(),
        );
        store.save(&state.paths)?;
        if let Ok(mut snapshot) = state.secrets.write() {
            *snapshot = store;
        }
    }
    state.db.upsert_account(&account)?;
    Ok(account)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use axum::routing::{get, post};
    use axum::{Form, Json, Router};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// Stand-in for Google's token + userinfo endpoints; records the token form it received.
    /// `token_status` and `userinfo` can be changed between sign-ins.
    struct FakeGoogle {
        base: String,
        seen: Arc<Mutex<Vec<HashMap<String, String>>>>,
        token_status: Arc<Mutex<u16>>,
        userinfo: Arc<Mutex<serde_json::Value>>,
    }

    async fn fake_google() -> FakeGoogle {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let token_status = Arc::new(Mutex::new(200u16));
        let userinfo = Arc::new(Mutex::new(
            serde_json::json!({"sub": "1001", "email": "me@example.com"}),
        ));
        let (log, status, info) = (seen.clone(), token_status.clone(), userinfo.clone());
        let app = Router::new()
            .route(
                "/token",
                post(move |Form(f): Form<HashMap<String, String>>| async move {
                    log.lock().unwrap().push(f);
                    let code = *status.lock().unwrap();
                    if code != 200 {
                        let err = serde_json::json!({"error": "invalid_grant", "error_description": "Bad Request"});
                        return (axum::http::StatusCode::from_u16(code).unwrap(), Json(err));
                    }
                    (
                        axum::http::StatusCode::OK,
                        Json(serde_json::json!({
                            "access_token": "at-123", "refresh_token": "rt-456",
                            "token_type": "Bearer", "expires_in": 3599
                        })),
                    )
                }),
            )
            .route(
                "/userinfo",
                get(move || async move { Json(info.lock().unwrap().clone()) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        FakeGoogle {
            base,
            seen,
            token_status,
            userinfo,
        }
    }

    fn google_config(state: &AppState, fake: &FakeGoogle) -> OAuthProviderConfig {
        let mut config = provider_config("google", state).unwrap();
        config.token_endpoint = format!("{}/token", fake.base);
        config.userinfo_endpoint = format!("{}/userinfo", fake.base);
        config
    }

    /// Start a sign-in, come back to its loopback with `query` (`{state}` is replaced by this
    /// sign-in's state) like the browser does, and return the page the tab shows.
    async fn come_back(state: &Arc<AppState>, config: OAuthProviderConfig, query: &str) -> String {
        let auth_url = begin_connect(state.clone(), config).await.unwrap();
        let q: HashMap<_, _> = url::Url::parse(&auth_url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        let redirect = url::Url::parse(&q["redirect_uri"]).unwrap();
        assert_eq!(redirect.host_str(), Some("127.0.0.1"));
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", redirect.port().unwrap()))
            .await
            .unwrap();
        let req = format!(
            "GET /callback?{} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            query.replace("{state}", &q["state"])
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut page = String::new();
        s.read_to_string(&mut page).await.unwrap();
        page
    }

    /// `come_back`, then a moment for the account to be saved: builds before the fix answered
    /// the tab first and saved after, so tests not about that ordering wait for it.
    async fn come_back_and_settle(state: &Arc<AppState>, config: OAuthProviderConfig) {
        come_back(state, config, "code=c0de&state={state}").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    async fn problem_after_sign_in(state: &AppState) -> serde_json::Value {
        for _ in 0..100 {
            let problem = state.sign_in_problem.lock().unwrap().clone();
            if let Some(p) = problem {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        serde_json::Value::Null
    }

    #[tokio::test]
    async fn connect_google_stores_token_by_account_and_routes_work_domain() {
        let (state, root) = crate::test_support::test_state();
        state.config.write().unwrap().work_domains = vec!["example.com".into()];
        let fake = fake_google().await;
        let mut store = SecretStore::default();
        store.set_api_key("GOOGLE_CLIENT_ID", "cid.apps.googleusercontent.com");
        store.set_api_key("GOOGLE_CLIENT_SECRET", "csecret");
        store.save(&state.paths).unwrap();

        let config = google_config(&state, &fake);
        assert_eq!(config.client_secret.as_deref(), Some("csecret"));
        let flow = OAuthPkceFlow::new();
        let pkce = OAuthPkceChallenge::generate();
        let auth_url = flow
            .build_authorize_url(&config, "http://127.0.0.1:1/callback", &pkce)
            .unwrap()
            .to_string();
        let url = url::Url::parse(&auth_url).unwrap();
        assert!(auth_url.starts_with("https://accounts.google.com/"));
        let q: HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(q["client_id"], "cid.apps.googleusercontent.com");
        assert_eq!(q["code_challenge_method"], "S256");
        assert!(q["scope"].contains("/auth/drive") && q["scope"].contains("calendar.readonly"));
        assert!(
            !auth_url.contains("csecret"),
            "client secret must not be in the URL"
        );

        // The browser returns from consent to the loopback redirect. The tab answers only once
        // the account is saved, so it is there as soon as the page arrives.
        let page = come_back(&state, config, "code=c0de&state={state}").await;
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
        let accounts = state.db.list_accounts().unwrap();
        assert_eq!(accounts.len(), 1, "account saved before the tab says so");
        let acct = &accounts[0];
        assert_eq!(acct.email, "me@example.com");
        assert_eq!(acct.kind, CloudAccountKind::GoogleWorkspace);
        assert_eq!(acct.profile, AccountProfile::Work);
        let saved = SecretStore::load(&state.paths).unwrap();
        let tok = saved.get_oauth_token(&acct.id.to_string()).unwrap();
        assert_eq!(tok.access_token, "at-123");
        assert_eq!(tok.refresh_token.as_deref(), Some("rt-456"));
        let form = &fake.seen.lock().unwrap()[0];
        assert_eq!(form["code"], "c0de");
        assert_eq!(form["client_secret"], "csecret");
        assert!(!form["code_verifier"].is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The provider signed the person in, but VXScribe could not finish (here: the token
    /// exchange is refused). The tab must not say "signed in"; it and the app say nothing was
    /// connected.
    #[tokio::test]
    async fn a_sign_in_that_cannot_finish_says_so_in_the_tab_and_the_app() {
        let (state, root) = crate::test_support::test_state();
        let fake = fake_google().await;
        *fake.token_status.lock().unwrap() = 400;
        let page = come_back(
            &state,
            google_config(&state, &fake),
            "code=c0de&state={state}",
        )
        .await;
        assert!(!page.starts_with("HTTP/1.1 200"), "{page}");
        assert!(!page.contains("Signed in"), "{page}");
        assert!(page.contains("Nothing was connected"), "{page}");
        let problem = problem_after_sign_in(&state).await;
        let msg = problem["message"].as_str().unwrap_or_default();
        assert!(msg.contains("Nothing was connected"), "{problem}");
        assert!(msg.contains("Google"), "{problem}");
        assert!(state.db.list_accounts().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The person says no on the consent page: the sign-in ends, and the app says so.
    #[tokio::test]
    async fn a_declined_consent_ends_the_sign_in_and_the_app_says_so() {
        let (state, root) = crate::test_support::test_state();
        let fake = fake_google().await;
        let page = come_back(
            &state,
            google_config(&state, &fake),
            "error=access_denied&state={state}",
        )
        .await;
        assert!(page.contains("Nothing was connected"), "{page}");
        let problem = problem_after_sign_in(&state).await;
        let msg = problem["message"].as_str().unwrap_or_default();
        assert!(msg.contains("Nothing was connected"), "{problem}");
        assert!(fake.seen.lock().unwrap().is_empty(), "no token exchange");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Two different logins that report the same email stay two accounts, each with its own
    /// token; signing the first one in again updates it instead of adding a third.
    #[tokio::test]
    async fn two_logins_with_one_email_stay_two_accounts() {
        let (state, root) = crate::test_support::test_state();
        let fake = fake_google().await;
        come_back_and_settle(&state, google_config(&state, &fake)).await;
        *fake.userinfo.lock().unwrap() =
            serde_json::json!({"sub": "2002", "email": "me@example.com"});
        come_back_and_settle(&state, google_config(&state, &fake)).await;
        let accounts = state.db.list_accounts().unwrap();
        assert_eq!(accounts.len(), 2, "{accounts:?}");
        assert_ne!(accounts[0].id, accounts[1].id);
        *fake.userinfo.lock().unwrap() =
            serde_json::json!({"sub": "1001", "email": "me@example.com"});
        come_back_and_settle(&state, google_config(&state, &fake)).await;
        assert_eq!(state.db.list_accounts().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(root);
    }

    /// An account saved by an older build (no provider id, email in another case) is the same
    /// login when it signs in again: no duplicate, and its choices are kept.
    #[tokio::test]
    async fn an_older_account_is_matched_by_email_in_any_case() {
        let (state, root) = crate::test_support::test_state();
        let old = ConnectedAccount {
            id: Uuid::new_v4(),
            label: "Me@Example.com".into(),
            email: "Me@Example.com".into(),
            kind: CloudAccountKind::GoogleWorkspace,
            profile: AccountProfile::Personal,
            drive_root_folder_id: None,
            drive_root_folder_name: Some("Kept".into()),
            calendar_enabled: false,
            drive_enabled: true,
            mail_invite_lookup_enabled: false,
            connected_at: Utc::now(),
        };
        state.db.upsert_account(&old).unwrap();
        let fake = fake_google().await;
        come_back_and_settle(&state, google_config(&state, &fake)).await;
        let accounts = state.db.list_accounts().unwrap();
        assert_eq!(accounts.len(), 1, "{accounts:?}");
        assert_eq!(accounts[0].id, old.id);
        assert_eq!(accounts[0].drive_root_folder_name.as_deref(), Some("Kept"));
        assert!(!accounts[0].calendar_enabled);
        let _ = std::fs::remove_dir_all(root);
    }

    /// If secrets.json cannot be rewritten, Remove fails without forgetting the account, so
    /// pressing Remove again (once the file can be written) removes both row and token.
    #[tokio::test]
    async fn a_remove_that_cannot_rewrite_secrets_keeps_the_account_for_a_retry() {
        let (state, root) = crate::test_support::test_state();
        let fake = fake_google().await;
        come_back_and_settle(&state, google_config(&state, &fake)).await;
        let id = state.db.list_accounts().unwrap()[0].id;
        // secrets.json is rewritten through this temporary file; a folder there blocks it.
        let tmp = state.paths.secrets_file.with_extension("json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(remove_account(&state, id).await.is_err());
        std::fs::remove_dir(&tmp).unwrap();
        assert_eq!(
            state.db.list_accounts().unwrap().len(),
            1,
            "kept for a retry"
        );
        remove_account(&state, id).await.unwrap();
        assert!(state.db.list_accounts().unwrap().is_empty());
        let saved = SecretStore::load(&state.paths).unwrap();
        assert!(saved.get_oauth_token(&id.to_string()).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The sign-in-cannot-start message names both halves Google needs.
    #[test]
    fn google_not_set_up_asks_for_the_id_and_the_secret() {
        let (mut state, root) = crate::test_support::test_state();
        std::sync::Arc::get_mut(&mut state).unwrap().oauth_builtin = BuiltinClients::default();
        if std::env::var_os("GOOGLE_CLIENT_ID").is_none() {
            let err = provider_config("google", &state).unwrap_err().to_string();
            assert!(
                err.contains("Client ID") && err.contains("Client secret"),
                "{err}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn missing_client_is_a_missing_credential() {
        let (state, root) = crate::test_support::test_state();
        // The test build has no Microsoft app; MS_CLIENT_ID is not in this environment either.
        if std::env::var_os("MS_CLIENT_ID").is_none() {
            let err = provider_config("microsoft", &state).unwrap_err();
            assert!(matches!(err, VxError::MissingCredential { .. }), "{err}");
        }
        assert!(matches!(
            provider_config("yahoo", &state),
            Err(VxError::InvalidInput(_))
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn built_in_clients_work_with_an_empty_store_and_a_saved_one_wins() {
        let (mut state, root) = crate::test_support::test_state();
        std::sync::Arc::get_mut(&mut state).unwrap().oauth_builtin = BuiltinClients {
            microsoft_client_id: Some("ms-builtin-id"),
            ..crate::test_support::TEST_BUILTIN
        };
        if std::env::var_os("GOOGLE_CLIENT_ID").is_none() {
            let g = provider_config("google", &state).unwrap();
            assert_eq!(g.client_id, "builtin-id.apps.googleusercontent.com");
            assert_eq!(g.client_secret.as_deref(), Some("builtin-secret"));
        }
        if std::env::var_os("MS_CLIENT_ID").is_none() {
            let m = provider_config("microsoft", &state).unwrap();
            assert_eq!(m.client_id, "ms-builtin-id");
            assert!(
                m.auth_endpoint
                    .starts_with("https://login.microsoftonline.com/")
            );
        }
        // A client saved in Settings wins, and never borrows the built-in secret.
        let mut store = SecretStore::default();
        store.set_api_key("GOOGLE_CLIENT_ID", "mine.apps.googleusercontent.com");
        store.save(&state.paths).unwrap();
        let g = provider_config("google", &state).unwrap();
        assert_eq!(g.client_id, "mine.apps.googleusercontent.com");
        assert_eq!(g.client_secret, None);
        let _ = std::fs::remove_dir_all(root);
    }
}

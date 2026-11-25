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
/// client (no secret), any organization + personal accounts, redirect `http://localhost/callback`.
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
    let missing = |label: &str| VxError::MissingCredential {
        provider: provider.into(),
        detail: format!(
            "{label} sign-in is not set up in this copy of VXScribe. \
             Add a {label} sign-in app (Client ID) in Settings › Sign-in apps."
        ),
    };
    match provider {
        "google" => {
            // A saved client brings its own secret; the built-in secret pairs only with the
            // built-in ID.
            let (id, secret) = match get("GOOGLE_CLIENT_ID") {
                Some(id) => (id, get("GOOGLE_CLIENT_SECRET")),
                None => (
                    builtin("GOOGLE_CLIENT_ID").ok_or_else(|| missing("Google"))?,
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
                .ok_or_else(|| missing("Microsoft"))?,
        )),
        other => Err(VxError::InvalidInput(format!(
            "unknown provider {other:?}; expected google or microsoft"
        ))),
    }
}

/// Bind the loopback callback, return the authorize URL, and finish the sign-in in the
/// background once the browser comes back.
pub async fn begin_connect(state: Arc<AppState>, config: OAuthProviderConfig) -> VxResult<String> {
    let listener = LoopbackListener::bind(&config.loopback_host).await?;
    let redirect_uri = listener.redirect_uri().to_owned();
    let pkce = OAuthPkceChallenge::generate();
    let flow = OAuthPkceFlow::new();
    let auth_url = flow
        .build_authorize_url(&config, &redirect_uri, &pkce)?
        .to_string();
    set_sign_in_problem(&state, None);
    tokio::spawn(async move {
        let provider = config.kind.as_str();
        match finish_connect(&state, &flow, &config, listener, &redirect_uri, &pkce).await {
            Ok(acct) => {
                tracing::info!(provider, account_id = %acct.id, kind = acct.kind.as_str(), "account connected")
            }
            Err(err) => {
                tracing::warn!(provider, error = %err, "account sign-in did not complete");
                if let VxError::Auth { detail, .. } = &err
                    && detail.starts_with(vx_cloud::oauth::ADMIN_APPROVAL_NEEDED)
                {
                    let link = vx_cloud::oauth::microsoft_admin_consent_url(&config);
                    set_sign_in_problem(
                        &state,
                        Some(serde_json::json!({
                            "message": format!("{detail} Send this link to an admin of your organisation. After they approve, their browser may show a page that does not load; that is expected. Then press Connect Microsoft again."),
                            "admin_link": link,
                        })),
                    );
                }
            }
        }
    });
    Ok(auth_url)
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
    let code = listener.wait_for_code(&pkce.state, CONNECT_TIMEOUT).await?;
    let token = flow
        .exchange_code(config, redirect_uri, &code, &pkce.code_verifier)
        .await?;
    let email = flow.account_email(config, &token.access_token).await?;
    let domain = email.rsplit('@').next().unwrap_or_default().to_owned();
    let kind = match config.kind {
        CloudAccountKind::Microsoft365 => CloudAccountKind::Microsoft365,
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
    let existing = state
        .db
        .list_accounts()?
        .into_iter()
        .find(|a| a.kind == kind && a.email == email);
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
            drive_enabled: kind != CloudAccountKind::Microsoft365,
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
    Ok(account)
}

/// Forget an account: its row and its OAuth token. The provider-side grant stays until the
/// person revokes it in their Google / Microsoft account settings.
pub async fn remove_account(state: &AppState, id: Uuid) -> VxResult<()> {
    if !state.db.delete_account(id)? {
        return Err(VxError::NotFound(format!("account {id}")));
    }
    let _guard = SECRETS_WRITE.lock().await;
    let mut store = SecretStore::load(&state.paths)?;
    store.remove_oauth_token(&id.to_string());
    store.save(&state.paths)?;
    if let Ok(mut snapshot) = state.secrets.write() {
        *snapshot = store;
    }
    Ok(())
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
    async fn fake_google() -> (String, Arc<Mutex<Vec<HashMap<String, String>>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let app = Router::new()
            .route(
                "/token",
                post(move |Form(f): Form<HashMap<String, String>>| async move {
                    log.lock().unwrap().push(f);
                    Json(serde_json::json!({
                        "access_token": "at-123", "refresh_token": "rt-456",
                        "token_type": "Bearer", "expires_in": 3599
                    }))
                }),
            )
            .route(
                "/userinfo",
                get(|| async { Json(serde_json::json!({"email": "me@example.com"})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, seen)
    }

    #[tokio::test]
    async fn connect_google_stores_token_by_account_and_routes_work_domain() {
        let (state, root) = crate::test_support::test_state();
        state.config.write().unwrap().work_domains = vec!["example.com".into()];
        let (base, seen) = fake_google().await;
        let mut store = SecretStore::default();
        store.set_api_key("GOOGLE_CLIENT_ID", "cid.apps.googleusercontent.com");
        store.set_api_key("GOOGLE_CLIENT_SECRET", "csecret");
        store.save(&state.paths).unwrap();

        let mut config = provider_config("google", &state).unwrap();
        assert_eq!(config.client_secret.as_deref(), Some("csecret"));
        config.token_endpoint = format!("{base}/token");
        config.userinfo_endpoint = format!("{base}/userinfo");
        let auth_url = begin_connect(state.clone(), config).await.unwrap();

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

        // The browser returns from consent to the loopback redirect.
        let redirect = url::Url::parse(&q["redirect_uri"]).unwrap();
        assert_eq!(redirect.host_str(), Some("127.0.0.1"));
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", redirect.port().unwrap()))
            .await
            .unwrap();
        let req = format!(
            "GET /callback?code=c0de&state={} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            q["state"]
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut page = String::new();
        s.read_to_string(&mut page).await.unwrap();
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");

        let mut accounts = Vec::new();
        for _ in 0..100 {
            accounts = state.db.list_accounts().unwrap();
            if !accounts.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(accounts.len(), 1, "account saved after callback");
        let acct = &accounts[0];
        assert_eq!(acct.email, "me@example.com");
        assert_eq!(acct.kind, CloudAccountKind::GoogleWorkspace);
        assert_eq!(acct.profile, AccountProfile::Work);
        let saved = SecretStore::load(&state.paths).unwrap();
        let tok = saved.get_oauth_token(&acct.id.to_string()).unwrap();
        assert_eq!(tok.access_token, "at-123");
        assert_eq!(tok.refresh_token.as_deref(), Some("rt-456"));
        let form = &seen.lock().unwrap()[0];
        assert_eq!(form["code"], "c0de");
        assert_eq!(form["client_secret"], "csecret");
        assert!(!form["code_verifier"].is_empty());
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

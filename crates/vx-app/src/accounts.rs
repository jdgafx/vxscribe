//! "Connect Google / Microsoft": the UI asks for an authorize URL, the user consents in their
//! browser, and the PKCE loopback callback stores the token in `secrets.json` keyed by the new
//! account's UUID (what `vx_cloud::SecretStoreCredentials` reads). Tokens never leave the daemon.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use uuid::Uuid;
use vx_cloud::{LoopbackListener, OAuthPkceChallenge, OAuthPkceFlow, OAuthProviderConfig};
use vx_core::{
    AccountProfile, CloudAccountKind, ConnectedAccount, SecretStore, VxError, VxResult, XdgPaths,
};

use crate::server::AppState;

/// The consent tab may sit unattended for a while; clicking Connect again starts a fresh flow.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(12 * 60 * 60);

/// Serializes load -> modify -> save of `secrets.json` across concurrent sign-ins.
pub(crate) static SECRETS_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// OAuth client for `provider` ("google" | "microsoft"), read from `secrets.json` at request
/// time (so a client saved after start works), falling back to the process env.
pub fn provider_config(provider: &str, paths: &XdgPaths) -> VxResult<OAuthProviderConfig> {
    let store = SecretStore::load(paths)?;
    let get = |name: &str| {
        store
            .get_api_key(name)
            .map(str::to_owned)
            .or_else(|| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
    };
    let missing = |provider: &str, name: &str| VxError::MissingCredential {
        provider: provider.into(),
        detail: format!("OAuth client not configured: set {name} in the secret store"),
    };
    match provider {
        "google" => Ok(OAuthProviderConfig::google(
            CloudAccountKind::GooglePersonal, // refined from the email once signed in
            get("GOOGLE_CLIENT_ID").ok_or_else(|| missing("google", "GOOGLE_CLIENT_ID"))?,
            get("GOOGLE_CLIENT_SECRET"),
        )),
        "microsoft" => Ok(OAuthProviderConfig::microsoft365(
            get("MS_CLIENT_ID").ok_or_else(|| missing("microsoft", "MS_CLIENT_ID"))?,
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
    tokio::spawn(async move {
        let provider = config.kind.as_str();
        match finish_connect(&state, &flow, &config, listener, &redirect_uri, &pkce).await {
            Ok(acct) => {
                tracing::info!(provider, account_id = %acct.id, kind = acct.kind.as_str(), "account connected")
            }
            Err(err) => tracing::warn!(provider, error = %err, "account sign-in did not complete"),
        }
    });
    Ok(auth_url)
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
    let account = ConnectedAccount {
        id: existing.as_ref().map_or_else(Uuid::new_v4, |a| a.id),
        label: email.clone(),
        email,
        kind,
        profile: if work {
            AccountProfile::WorkPme
        } else {
            AccountProfile::Personal
        },
        drive_root_folder_id: existing
            .as_ref()
            .and_then(|a| a.drive_root_folder_id.clone()),
        drive_root_folder_name: existing.and_then(|a| a.drive_root_folder_name),
        calendar_enabled: true,
        drive_enabled: kind != CloudAccountKind::Microsoft365,
        mail_invite_lookup_enabled: false,
        connected_at: Utc::now(),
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
                get(|| async {
                    Json(serde_json::json!({"email": "chris@primemarketingexperts.com"}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, seen)
    }

    #[tokio::test]
    async fn connect_google_stores_token_by_account_and_routes_work_domain() {
        let (state, root) = crate::test_support::test_state();
        let (base, seen) = fake_google().await;
        let mut store = SecretStore::default();
        store.set_api_key("GOOGLE_CLIENT_ID", "cid.apps.googleusercontent.com");
        store.set_api_key("GOOGLE_CLIENT_SECRET", "csecret");
        store.save(&state.paths).unwrap();

        let mut config = provider_config("google", &state.paths).unwrap();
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
        assert_eq!(acct.email, "chris@primemarketingexperts.com");
        assert_eq!(acct.kind, CloudAccountKind::GoogleWorkspace);
        assert_eq!(acct.profile, AccountProfile::WorkPme);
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
        // MS_CLIENT_ID is not set in this environment, nor in the empty store.
        if std::env::var_os("MS_CLIENT_ID").is_none() {
            let err = provider_config("microsoft", &state.paths).unwrap_err();
            assert!(matches!(err, VxError::MissingCredential { .. }), "{err}");
        }
        assert!(matches!(
            provider_config("yahoo", &state.paths),
            Err(VxError::InvalidInput(_))
        ));
        let _ = std::fs::remove_dir_all(root);
    }
}

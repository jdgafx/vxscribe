use async_trait::async_trait;
use chrono::{Duration, Utc};
use vx_core::{ConnectedAccount, SecretStore, VxError, VxResult, XdgPaths};

use crate::oauth::{OAuthPkceFlow, OAuthProviderConfig};

/// Secret key prefixes stored in `SecretStore` api keys as `<prefix>:<account uuid>`.
pub const ICS_URL_KEY: &str = "ics_url";
pub const CALDAV_URL_KEY: &str = "caldav_url";
pub const CALDAV_PASSWORD_KEY: &str = "caldav_password";

/// Supplies per-account credentials to the calendar and Drive clients, which only receive a
/// `ConnectedAccount` through the vx-core traits.
#[async_trait]
pub trait CredentialSource: Send + Sync {
    /// A currently valid OAuth bearer access token for `account` (refreshed if needed).
    async fn bearer_token(&self, account: &ConnectedAccount) -> VxResult<String>;

    /// A non-OAuth per-account secret (`ics_url`, `caldav_url`, `caldav_password`).
    async fn account_secret(&self, account: &ConnectedAccount, key: &str) -> VxResult<String>;
}

/// Reads tokens from the chmod-600 `SecretStore` (keyed by account UUID) and transparently
/// refreshes expiring OAuth tokens, persisting the renewed record back to the store.
pub struct SecretStoreCredentials {
    paths: XdgPaths,
    flow: OAuthPkceFlow,
    providers: Vec<OAuthProviderConfig>,
    // Serializes load -> refresh -> save so concurrent jobs cannot clobber each other's writes.
    lock: tokio::sync::Mutex<()>,
}

impl SecretStoreCredentials {
    pub fn new(paths: XdgPaths, providers: Vec<OAuthProviderConfig>) -> Self {
        Self::with_flow(paths, providers, OAuthPkceFlow::new())
    }

    pub fn with_flow(
        paths: XdgPaths,
        providers: Vec<OAuthProviderConfig>,
        flow: OAuthPkceFlow,
    ) -> Self {
        Self {
            paths,
            flow,
            providers,
            lock: tokio::sync::Mutex::new(()),
        }
    }
}

#[async_trait]
impl CredentialSource for SecretStoreCredentials {
    async fn bearer_token(&self, account: &ConnectedAccount) -> VxResult<String> {
        let _guard = self.lock.lock().await;
        let store = SecretStore::load(&self.paths)?;
        let key = account.id.to_string();
        let provider = account.kind.as_str();
        let token =
            store
                .get_oauth_token(&key)
                .cloned()
                .ok_or_else(|| VxError::MissingCredential {
                    provider: provider.into(),
                    detail: format!("no OAuth token stored for account {}", account.label),
                })?;

        let fresh = token
            .expires_at
            .is_none_or(|exp| exp > Utc::now() + Duration::seconds(60));
        if fresh {
            return Ok(token.access_token);
        }

        let refresh = token
            .refresh_token
            .as_deref()
            .ok_or_else(|| VxError::Auth {
                provider: provider.into(),
                detail: "access token expired and no refresh token stored; sign in again".into(),
            })?;
        let config = self
            .providers
            .iter()
            .find(|c| c.kind == account.kind)
            .ok_or_else(|| {
                VxError::Config(format!("no OAuth provider configured for {provider}"))
            })?;
        let renewed = self.flow.refresh_token(config, refresh).await?;
        let access = renewed.access_token.clone();
        // Re-read so writes made by others during the HTTP call are not clobbered.
        let mut store = SecretStore::load(&self.paths)?;
        store.set_oauth_token(key, renewed);
        store.save(&self.paths)?;
        Ok(access)
    }

    async fn account_secret(&self, account: &ConnectedAccount, key: &str) -> VxResult<String> {
        let store = SecretStore::load(&self.paths)?;
        let name = format!("{key}:{}", account.id);
        store
            .get_api_key(&name)
            .map(str::to_owned)
            .ok_or_else(|| VxError::MissingCredential {
                provider: account.kind.as_str().into(),
                detail: format!("secret `{name}` not configured"),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MockServer, account, json};
    use vx_core::config::OAuthTokenRecord;
    use vx_core::{AccountProfile, CloudAccountKind};

    fn temp_paths() -> XdgPaths {
        let dir = std::env::temp_dir().join(format!("vx-cloud-test-{}", uuid::Uuid::new_v4()));
        XdgPaths {
            config_dir: dir.clone(),
            data_dir: dir.join("data"),
            state_dir: dir.join("state"),
            recordings_dir: dir.join("rec"),
            config_file: dir.join("config.json"),
            secrets_file: dir.join("secrets.json"),
            db_file: dir.join("db.sqlite"),
        }
    }

    #[tokio::test]
    async fn expired_token_is_refreshed_and_persisted() {
        let server = MockServer::start(|_| {
            vec![json(
                200,
                r#"{"access_token":"new-at","token_type":"Bearer","expires_in":3600}"#,
            )]
        })
        .await;
        let paths = temp_paths();
        let acct = account(CloudAccountKind::GooglePersonal, AccountProfile::Personal);
        let mut store = SecretStore::default();
        store.set_oauth_token(
            acct.id.to_string(),
            OAuthTokenRecord {
                access_token: "old-at".into(),
                refresh_token: Some("rt-1".into()),
                token_type: "Bearer".into(),
                scope: None,
                expires_at: Some(Utc::now() - Duration::minutes(5)),
                client_id: Some("cid".into()),
            },
        );
        store.save(&paths).unwrap();

        let mut cfg = OAuthProviderConfig::google(CloudAccountKind::GooglePersonal, "cid", None);
        cfg.token_endpoint = format!("{}/token", server.base);
        let creds = SecretStoreCredentials::new(paths.clone(), vec![cfg]);

        assert_eq!(creds.bearer_token(&acct).await.unwrap(), "new-at");
        let saved = SecretStore::load(&paths).unwrap();
        let rec = saved.get_oauth_token(&acct.id.to_string()).unwrap();
        assert_eq!(rec.access_token, "new-at");
        // Google omits refresh_token on refresh: the old one must be kept.
        assert_eq!(rec.refresh_token.as_deref(), Some("rt-1"));
        // Second call uses the fresh token without another HTTP round-trip.
        assert_eq!(creds.bearer_token(&acct).await.unwrap(), "new-at");
        assert_eq!(server.requests().len(), 1);
        let _ = std::fs::remove_dir_all(&paths.config_dir);
    }

    #[tokio::test]
    async fn missing_token_and_secret_fail_closed() {
        let paths = temp_paths();
        let acct = account(CloudAccountKind::GenericIcsFeed, AccountProfile::Personal);
        let creds = SecretStoreCredentials::new(paths, vec![]);
        assert!(matches!(
            creds.bearer_token(&acct).await,
            Err(VxError::MissingCredential { .. })
        ));
        assert!(matches!(
            creds.account_secret(&acct, ICS_URL_KEY).await,
            Err(VxError::MissingCredential { .. })
        ));
    }
}

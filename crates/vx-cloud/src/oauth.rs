use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use sha2::{Digest, Sha256};
use vx_core::{CloudAccountKind, VxError, VxResult, config::OAuthTokenRecord};

/// OAuth 2.0 + PKCE endpoints and scopes for a native cloud integration.
#[derive(Debug, Clone)]
pub struct OAuthProviderConfig {
    pub kind: CloudAccountKind,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub auth_endpoint: String,
    pub token_endpoint: String,
    pub scopes: Vec<String>,
}

/// Generated PKCE S256 verifier, challenge, and CSRF state.
#[derive(Debug, Clone)]
pub struct OAuthPkceChallenge {
    pub code_verifier: String,
    pub code_challenge: String,
    pub state: String,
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
        let challenge_hash = Sha256::digest(code_verifier.as_bytes());
        let code_challenge = URL_SAFE_NO_PAD.encode(challenge_hash);
        let state = URL_SAFE_NO_PAD.encode(state_bytes);

        Self {
            code_verifier,
            code_challenge,
            state,
        }
    }
}

/// Native OAuth 2.0 + PKCE localhost callback flow.
///
/// Worker 3 owns:
/// - Ephemeral `127.0.0.1` callback listener, authorization URL builder, and token exchange.
/// - Automatic refresh-token renewal persisted into `SecretStore` (chmod 600).
/// - Preconfigured profiles for Google Workspace/Personal and Microsoft 365 (`chris@ndai.dev`).
pub struct OAuthPkceFlow {
    _client: reqwest::Client,
}

impl OAuthPkceFlow {
    pub fn new() -> Self {
        Self {
            _client: reqwest::Client::new(),
        }
    }

    pub fn build_authorize_url(
        &self,
        config: &OAuthProviderConfig,
        redirect_uri: &str,
        pkce: &OAuthPkceChallenge,
    ) -> VxResult<url::Url> {
        let mut auth_url = url::Url::parse(&config.auth_endpoint)
            .map_err(|e| VxError::Auth {
                provider: config.kind.as_str().into(),
                detail: format!("invalid auth endpoint: {e}"),
            })?;
        auth_url
            .query_pairs_mut()
            .append_pair("client_id", &config.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", &config.scopes.join(" "))
            .append_pair("code_challenge", &pkce.code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &pkce.state);
        Ok(auth_url)
    }

    pub async fn exchange_code(
        &self,
        _config: &OAuthProviderConfig,
        _redirect_uri: &str,
        _code: &str,
        _code_verifier: &str,
    ) -> VxResult<OAuthTokenRecord> {
        Err(VxError::NotImplemented {
            subsystem: "vx-cloud",
            feature: "OAuthPkceFlow::exchange_code (Worker 3)",
        })
    }

    pub async fn refresh_token(
        &self,
        _config: &OAuthProviderConfig,
        _refresh_token: &str,
    ) -> VxResult<OAuthTokenRecord> {
        Err(VxError::NotImplemented {
            subsystem: "vx-cloud",
            feature: "OAuthPkceFlow::refresh_token (Worker 3)",
        })
    }
}

impl Default for OAuthPkceFlow {
    fn default() -> Self {
        Self::new()
    }
}

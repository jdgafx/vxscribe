use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{VxError, VxResult};
use crate::types::{AccountProfile, AudioFormat, ProviderVendor};

/// Standard XDG directories for Universal VXScribe.
#[derive(Debug, Clone)]
pub struct XdgPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub recordings_dir: PathBuf,
    pub config_file: PathBuf,
    pub secrets_file: PathBuf,
    pub db_file: PathBuf,
}

impl XdgPaths {
    /// Resolve XDG paths with safe fallbacks under `$HOME` and create directories if needed.
    pub fn resolve() -> VxResult<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| VxError::Config("HOME environment variable is not set".into()))?;

        let config_root = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let data_root = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        let state_root = std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"));

        let config_dir = config_root.join("universal-vxscribe");
        let data_dir = data_root.join("universal-vxscribe");
        let state_dir = state_root.join("universal-vxscribe");
        let recordings_dir = data_dir.join("recordings");

        Ok(Self {
            config_file: config_dir.join("config.json"),
            secrets_file: config_dir.join("secrets.json"),
            db_file: data_dir.join("vxscribe.db"),
            config_dir,
            data_dir,
            state_dir,
            recordings_dir,
        })
    }

    pub fn ensure_dirs(&self) -> VxResult<()> {
        for dir in [
            &self.config_dir,
            &self.data_dir,
            &self.state_dir,
            &self.recordings_dir,
        ] {
            fs::create_dir_all(dir)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.config_dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
}

/// Non-secret user preferences persisted in `$XDG_CONFIG_HOME/universal-vxscribe/config.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub bind_addr: String,
    pub external_base_url: Option<String>,
    pub default_stt_vendor: ProviderVendor,
    pub default_stt_model: String,
    pub default_llm_vendor: ProviderVendor,
    pub default_llm_model: String,
    pub default_audio_format: AudioFormat,
    pub sample_rate: u32,
    /// Start recording by itself when a call is seen. Off by default: the microphone opens only
    /// when Record is pressed, unless the user turns this on.
    pub auto_detect_meetings: bool,
    /// Use the free local Whisper engine automatically for 1-click tray & auto-detected recordings.
    #[serde(default = "default_auto_transcribe_local")]
    pub auto_transcribe_local: bool,
    pub auto_detect_speakerphone: bool,
    /// Mic segments within this many seconds of a matching monitor segment count as bleed.
    #[serde(default = "default_bleed_window_sec")]
    pub bleed_window_sec: f64,
    /// Minimum word-set Jaccard similarity for a mic segment to count as a monitor duplicate.
    #[serde(default = "default_bleed_jaccard")]
    pub bleed_jaccard: f64,
    pub default_profile: AccountProfile,
    /// Email domains whose meetings are routed to the Work account (e.g. `example.com`).
    pub work_domains: Vec<String>,
    /// Optional path to a built private Android APK served at `/download/vxscribe.apk`.
    pub android_apk_path: Option<PathBuf>,
    /// What meeting notes call the person recording (Channel 0). Unset: "the host".
    #[serde(default)]
    pub host_name: Option<String>,
}

fn default_auto_transcribe_local() -> bool {
    true
}

fn default_bleed_window_sec() -> f64 {
    1.5
}

fn default_bleed_jaccard() -> f64 {
    0.6
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:47821".to_string(),
            external_base_url: None,
            default_stt_vendor: ProviderVendor::Deepgram,
            default_stt_model: "nova-3".to_string(),
            default_llm_vendor: ProviderVendor::OpenRouter,
            default_llm_model: "openai/gpt-4.1-mini".to_string(),
            default_audio_format: AudioFormat::OggOpus,
            sample_rate: 16_000,
            auto_detect_meetings: false,
            auto_transcribe_local: default_auto_transcribe_local(),
            auto_detect_speakerphone: true,
            bleed_window_sec: default_bleed_window_sec(),
            bleed_jaccard: default_bleed_jaccard(),
            default_profile: AccountProfile::Personal,
            work_domains: Vec::new(),
            android_apk_path: None,
            host_name: None,
        }
    }
}

impl AppConfig {
    pub fn load_or_default(paths: &XdgPaths) -> VxResult<Self> {
        if !paths.config_file.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&paths.config_file)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self, paths: &XdgPaths) -> VxResult<()> {
        paths.ensure_dirs()?;
        let body = serde_json::to_string_pretty(self)?;
        fs::write(&paths.config_file, body)?;
        Ok(())
    }
}

/// Where a resolved secret originated (never contains the secret value itself).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKeySource {
    VxSecretStore,
    ProcessEnv,
    ShellProfileFile(PathBuf),
}

/// Chmod-600 JSON secret store for API keys and OAuth tokens.
/// Never logs or exposes secret values in `Debug`.
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct SecretStore {
    #[serde(default)]
    api_keys: BTreeMap<String, String>,
    #[serde(default)]
    oauth_tokens: BTreeMap<String, OAuthTokenRecord>,
    /// Only keys saved in this store count, not the environment or shell profiles (tests that
    /// must not depend on the keys of the machine they run on). Never saved.
    #[serde(skip)]
    saved_keys_only: bool,
}

impl std::fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretStore")
            .field("api_key_names", &self.api_keys.keys().collect::<Vec<_>>())
            .field(
                "oauth_account_ids",
                &self.oauth_tokens.keys().collect::<Vec<_>>(),
            )
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OAuthTokenRecord {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub token_type: String,
    pub scope: Option<String>,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub client_id: Option<String>,
}

impl std::fmt::Debug for OAuthTokenRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTokenRecord")
            .field("token_type", &self.token_type)
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl SecretStore {
    pub fn load(paths: &XdgPaths) -> VxResult<Self> {
        if !paths.secrets_file.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&paths.secrets_file)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self, paths: &XdgPaths) -> VxResult<()> {
        paths.ensure_dirs()?;
        let body = serde_json::to_string_pretty(self)?;
        let tmp_path = paths.secrets_file.with_extension("json.tmp");
        fs::write(&tmp_path, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&tmp_path, &paths.secrets_file)?;
        Ok(())
    }

    /// A store whose key lookups ignore the process environment and shell profile files.
    pub fn saved_keys_only(mut self) -> Self {
        self.saved_keys_only = true;
        self
    }

    pub fn set_api_key(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.api_keys.insert(name.into(), value.into());
    }

    pub fn get_api_key(&self, name: &str) -> Option<&str> {
        self.api_keys
            .get(name)
            .map(String::as_str)
            .filter(|v| !v.trim().is_empty())
    }

    pub fn remove_api_key(&mut self, name: &str) -> bool {
        self.api_keys.remove(name).is_some()
    }

    pub fn configured_api_key_names(&self) -> Vec<String> {
        self.api_keys.keys().cloned().collect()
    }

    pub fn set_oauth_token(&mut self, account_id: impl Into<String>, token: OAuthTokenRecord) {
        self.oauth_tokens.insert(account_id.into(), token);
    }

    pub fn get_oauth_token(&self, account_id: &str) -> Option<&OAuthTokenRecord> {
        self.oauth_tokens.get(account_id)
    }

    pub fn remove_oauth_token(&mut self, account_id: &str) -> bool {
        self.oauth_tokens.remove(account_id).is_some()
    }

    /// Resolve a provider API key: `secrets.json` first, then the process env and shell
    /// profile files (so `systemd --user`, which sources neither, still finds existing keys).
    pub fn resolve_provider_key(
        &self,
        vendor: ProviderVendor,
    ) -> Option<(String, SecretKeySource)> {
        let env_name = provider_key_name(vendor)?;
        if let Some(v) = self.get_api_key(env_name) {
            return Some((v.to_string(), SecretKeySource::VxSecretStore));
        }
        if self.saved_keys_only {
            return None;
        }
        discover_api_key(env_name)
    }
}

/// The `secrets.json` / environment variable name holding a vendor's API key
/// (`None` for local providers that need no key).
pub fn provider_key_name(vendor: ProviderVendor) -> Option<&'static str> {
    Some(match vendor {
        ProviderVendor::Deepgram => "DEEPGRAM_API_KEY",
        ProviderVendor::OpenRouter => "OPENROUTER_API_KEY",
        ProviderVendor::OpenAi => "OPENAI_API_KEY",
        ProviderVendor::Anthropic => "ANTHROPIC_API_KEY",
        ProviderVendor::Groq => "GROQ_API_KEY",
        ProviderVendor::AssemblyAi => "ASSEMBLYAI_API_KEY",
        ProviderVendor::Gemini => "GEMINI_API_KEY",
        ProviderVendor::ElevenLabs => "ELEVENLABS_API_KEY",
        ProviderVendor::LocalWhisper | ProviderVendor::LocalCli => return None,
    })
}

pub fn discover_deepgram_api_key() -> Option<(String, SecretKeySource)> {
    discover_api_key("DEEPGRAM_API_KEY")
}

/// Auto-discover an existing key such as `DEEPGRAM_API_KEY` (other local tools often read it
/// from the environment).
///
/// Lookup order (read-only, never executes shell code, never logs the value):
/// 1. Process environment variable `env_name`.
/// 2. User shell/systemd environment files where it is exported
///    (`~/.profile`, `~/.bashrc`, `~/.config/environment.d/*.conf`), enabling
///    automatic discovery even under `systemd --user` where `.bashrc`/`.profile` are not sourced.
pub fn discover_api_key(env_name: &str) -> Option<(String, SecretKeySource)> {
    if let Ok(val) = std::env::var(env_name) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some((trimmed.to_string(), SecretKeySource::ProcessEnv));
        }
    }

    let home = PathBuf::from(std::env::var_os("HOME")?);
    let mut candidates = vec![home.join(".profile"), home.join(".bashrc")];

    let env_d = home.join(".config/environment.d");
    if let Ok(entries) = fs::read_dir(&env_d) {
        let mut confs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("conf"))
            .collect();
        confs.sort();
        candidates.extend(confs);
    }

    for path in candidates {
        if let Some(val) = parse_env_assignment_from_file(&path, env_name) {
            return Some((val, SecretKeySource::ShellProfileFile(path)));
        }
    }

    None
}

/// Safe, non-executing parser for `export KEY=VALUE` or `KEY=VALUE` lines.
fn parse_env_assignment_from_file(path: &Path, key: &str) -> Option<String> {
    let contents = fs::read_to_string(path).ok()?;
    let mut found: Option<String> = None;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let stripped = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        let Some((lhs, rhs)) = stripped.split_once('=') else {
            continue;
        };
        if lhs.trim() != key {
            continue;
        }
        let val = rhs.trim();
        let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            &val[1..val.len() - 1]
        } else {
            val.split('#').next().unwrap_or("").trim()
        };

        if !unquoted.is_empty() && !unquoted.starts_with('$') {
            found = Some(unquoted.to_string());
        }
    }

    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_export_lines_safely() {
        let dir = std::env::temp_dir().join(format!("vx-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("profile");
        fs::write(
            &file,
            "# comment\nexport DEEPGRAM_API_KEY=\"dg_test_value_123\"\n",
        )
        .unwrap();
        let parsed = parse_env_assignment_from_file(&file, "DEEPGRAM_API_KEY");
        assert_eq!(parsed.as_deref(), Some("dg_test_value_123"));
        let _ = fs::remove_dir_all(&dir);
    }
}

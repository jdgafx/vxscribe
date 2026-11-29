use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use qrcode::QrCode;
use qrcode::render::svg;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vx_core::{AppConfig, Database, PairedDevice, VxError, VxResult};

/// Returned ONCE when generating a QR code to pair a phone (Android APK or mobile PWA).
/// The server stores ONLY the SHA-256 hash; the phone stores ONLY this 256-bit token
/// and holds ZERO cloud OAuth credentials (zero re-sign-in).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingBundle {
    pub device_id: Uuid,
    pub server_url: String,
    pub pairing_uri: String,
    /// The phone web app's link, `https://<daemon>/#token=<token>`, when the daemon is reachable
    /// over HTTPS (a browser only allows the microphone and an installable app there). The QR
    /// encodes this link then: the phone camera opens it, and the app keeps the token.
    #[serde(default)]
    pub web_url: Option<String>,
    pub qr_svg: String,
    /// When `qr_svg` holds the web app link: a second QR with `pairing_uri`, for the Android app
    /// (its camera hand-off only opens `vxscribe://pair`). The same device token is in both.
    #[serde(default)]
    pub app_qr_svg: Option<String>,
}

pub fn issue_device_pairing(
    db: &Database,
    device_name: &str,
    platform: &str,
    server_url: &str,
) -> VxResult<PairingBundle> {
    let mut raw_token = [0u8; 32];
    rand::rng().fill_bytes(&mut raw_token);
    let token_b64 = URL_SAFE_NO_PAD.encode(raw_token);
    let token_sha256 = sha256_hex(token_b64.as_bytes());

    let device = PairedDevice {
        id: Uuid::new_v4(),
        device_name: device_name.to_string(),
        platform: platform.to_string(),
        token_sha256,
        created_at: Utc::now(),
        last_seen_at: None,
        revoked_at: None,
    };
    db.insert_paired_device(&device)?;

    let payload = serde_json::json!({
        "v": 1,
        "server": server_url,
        "device_id": device.id,
        "token": token_b64,
    });
    let pairing_uri = format!(
        "vxscribe://pair?data={}",
        URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes())
    );

    let web_url = server_url
        .starts_with("https://")
        .then(|| format!("{}/#token={token_b64}", server_url.trim_end_matches('/')));
    let qr_svg = qr(web_url.as_deref().unwrap_or(&pairing_uri))?;
    let app_qr_svg = web_url.is_some().then(|| qr(&pairing_uri)).transpose()?;

    Ok(PairingBundle {
        device_id: device.id,
        server_url: server_url.to_string(),
        pairing_uri,
        web_url,
        qr_svg,
        app_qr_svg,
    })
}

fn qr(text: &str) -> VxResult<String> {
    let code = QrCode::new(text.as_bytes())
        .map_err(|e| VxError::InvalidInput(format!("QR generation failed: {e}")))?;
    Ok(code
        .render::<svg::Color<'_>>()
        .min_dimensions(240, 240)
        .quiet_zone(true)
        .build())
}

/// URL the phone will call back on. Fails closed instead of guessing: the bind address is
/// loopback or `0.0.0.0` in every setup where the desktop owner can still reach the daemon.
pub fn pairing_base_url(config: &AppConfig) -> VxResult<String> {
    let url = config
        .external_base_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| {
            VxError::Config(
                "no phone-reachable URL: run `vxscribe serve --bind 0.0.0.0:47821 --external-url \
                 http://<tailscale-ip>:47821` or set external_base_url in config.json"
                    .into(),
            )
        })?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(VxError::Config(format!(
            "external_base_url must start with http:// or https://, got {url:?}"
        )));
    }
    Ok(url.trim_end_matches('/').to_string())
}

pub fn verify_bearer_token(db: &Database, token: &str) -> VxResult<Option<PairedDevice>> {
    let hash = sha256_hex(token.as_bytes());
    let found = db.find_active_device_by_token_hash(&hash)?;
    if let Some(ref dev) = found {
        db.touch_paired_device(dev.id)?;
    }
    Ok(found)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_round_trip_stores_only_hash() {
        let db = Database::open_in_memory().unwrap();
        let bundle =
            issue_device_pairing(&db, "Test Phone", "android", "http://100.118.93.48:47821")
                .unwrap();
        assert!(bundle.qr_svg.contains("<svg"));

        let data = bundle
            .pairing_uri
            .strip_prefix("vxscribe://pair?data=")
            .unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(data).unwrap()).unwrap();
        assert_eq!(payload["server"], "http://100.118.93.48:47821");
        let token = payload["token"].as_str().unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(token).unwrap().len(), 32);

        let stored = db.list_paired_devices().unwrap();
        assert_eq!(stored.len(), 1);
        assert_ne!(stored[0].token_sha256, token);

        let device = verify_bearer_token(&db, token)
            .unwrap()
            .expect("token must verify");
        assert_eq!(device.id, bundle.device_id);
        assert!(verify_bearer_token(&db, "wrong-token").unwrap().is_none());
        assert!(bundle.web_url.is_none(), "no web app link without HTTPS");
        assert!(bundle.app_qr_svg.is_none(), "the one QR already is the app's");
    }

    #[test]
    fn an_https_daemon_pairs_the_phone_web_app_with_a_link() {
        let db = Database::open_in_memory().unwrap();
        let url = "https://desktop.example-tailnet.ts.net:8443";
        let bundle = issue_device_pairing(&db, "Phone (web app)", "phone", url).unwrap();
        let link = bundle.web_url.clone().unwrap();
        assert!(
            bundle.app_qr_svg.as_deref().is_some_and(|q| q.contains("<svg")),
            "the Android app gets its own vxscribe://pair QR"
        );
        let token = link.strip_prefix(&format!("{url}/#token=")).unwrap();
        assert_eq!(
            verify_bearer_token(&db, token).unwrap().unwrap().id,
            bundle.device_id
        );
    }

    #[test]
    fn pairing_base_url_requires_external_url() {
        let mut cfg = AppConfig::default();
        assert!(pairing_base_url(&cfg).is_err());
        cfg.bind_addr = "0.0.0.0:47821".into();
        assert!(pairing_base_url(&cfg).is_err());
        cfg.external_base_url = Some("100.118.93.48:47821".into());
        assert!(pairing_base_url(&cfg).is_err());
        cfg.external_base_url = Some("http://100.118.93.48:47821/".into());
        assert_eq!(
            pairing_base_url(&cfg).unwrap(),
            "http://100.118.93.48:47821"
        );
    }
}

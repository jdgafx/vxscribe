use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use qrcode::QrCode;
use qrcode::render::svg;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vx_core::{Database, PairedDevice, VxError, VxResult};

/// Returned ONCE when generating a QR code to pair a phone (Android APK or mobile PWA).
/// The server stores ONLY the SHA-256 hash; the phone stores ONLY this 256-bit token
/// and holds ZERO cloud OAuth credentials (zero re-sign-in).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingBundle {
    pub device_id: Uuid,
    pub server_url: String,
    pub pairing_uri: String,
    pub qr_svg: String,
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

    let code = QrCode::new(pairing_uri.as_bytes())
        .map_err(|e| VxError::InvalidInput(format!("QR generation failed: {e}")))?;
    let qr_svg = code
        .render::<svg::Color<'_>>()
        .min_dimensions(240, 240)
        .quiet_zone(true)
        .build();

    Ok(PairingBundle {
        device_id: device.id,
        server_url: server_url.to_string(),
        pairing_uri,
        qr_svg,
    })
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

//! Chrome native messaging for the VX Scribe extension: Chrome starts `vxscribe extension-host`
//! (through a small wrapper, since Chrome passes the caller's origin as the first argument) and
//! the extension asks it where the daemon is and for the owner token. Only the pinned extension
//! ID is listed in the host manifest's `allowed_origins`, and the host checks the origin again.
//! The Deepgram key is never handed out: it stays in the daemon, which streams to Deepgram.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::json;
use vx_core::{AppConfig, VxError, VxResult, XdgPaths};

use crate::auth::EXTENSION_ID;

pub const HOST_NAME: &str = "com.vxscribe.daemon";

pub fn extension_origin() -> String {
    format!("chrome-extension://{EXTENSION_ID}/")
}

/// Read one native-messaging frame (32-bit native-endian length, then JSON).
pub fn read_frame(input: &mut impl Read) -> VxResult<Option<serde_json::Value>> {
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_ne_bytes(len) as usize;
    if len > 1 << 20 {
        return Err(VxError::InvalidInput("native message too large".into()));
    }
    let mut body = vec![0u8; len];
    input.read_exact(&mut body)?;
    Ok(Some(serde_json::from_slice(&body)?))
}

pub fn write_frame(output: &mut impl Write, value: &serde_json::Value) -> VxResult<()> {
    let body = serde_json::to_vec(value)?;
    output.write_all(&(body.len() as u32).to_ne_bytes())?;
    output.write_all(&body)?;
    output.flush()?;
    Ok(())
}

/// The answer to `{"type":"pair"}`.
pub fn pairing_reply(paths: &XdgPaths, caller_origin: Option<&str>) -> serde_json::Value {
    if caller_origin != Some(extension_origin().as_str()) {
        return json!({"ok": false, "error": "this host only answers the VX Scribe extension"});
    }
    let port = AppConfig::load_or_default(paths)
        .ok()
        .and_then(|c| c.bind_addr.parse::<SocketAddr>().ok())
        .map_or(47821, |a| a.port());
    match crate::auth::load_or_create_owner_token(paths) {
        Ok(token) => json!({"ok": true, "url": format!("http://127.0.0.1:{port}"), "token": token}),
        Err(err) => json!({"ok": false, "error": format!("cannot read the owner token: {err}")}),
    }
}

/// Serve requests from Chrome on stdin/stdout until it closes the pipe.
pub fn serve_one(paths: &XdgPaths, args: &[String]) -> VxResult<()> {
    let origin = args
        .iter()
        .find(|a| a.starts_with("chrome-extension://"))
        .map(String::as_str);
    let (mut input, mut output) = (std::io::stdin().lock(), std::io::stdout().lock());
    while let Some(request) = read_frame(&mut input)? {
        let reply = match request.get("type").and_then(|t| t.as_str()) {
            Some("pair") => pairing_reply(paths, origin),
            _ => json!({"ok": false, "error": "unknown request"}),
        };
        write_frame(&mut output, &reply)?;
    }
    Ok(())
}

fn browser_host_dirs() -> VxResult<Vec<PathBuf>> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| VxError::Config("HOME is not set".into()))?;
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    Ok([
        "google-chrome",
        "google-chrome-beta",
        "chromium",
        "BraveSoftware/Brave-Browser",
    ]
    .iter()
    .map(|b| config.join(b).join("NativeMessagingHosts"))
    .collect())
}

pub fn host_manifest(wrapper: &Path) -> serde_json::Value {
    json!({
        "name": HOST_NAME,
        "description": "VX Scribe daemon pairing for the VX Scribe Chrome extension",
        "path": wrapper,
        "type": "stdio",
        "allowed_origins": [extension_origin()],
    })
}

/// Write the wrapper script (in the private config folder) and one host manifest per browser.
pub fn install(paths: &XdgPaths, dir: Option<PathBuf>) -> VxResult<Vec<PathBuf>> {
    let exe = std::env::current_exe()?;
    let wrapper_dir = paths.config_dir.join("native-host");
    std::fs::create_dir_all(&wrapper_dir)?;
    let wrapper = wrapper_dir.join("vxscribe-extension-host");
    let script = format!(
        "#!/bin/sh\nexec '{}' extension-host \"$@\"\n",
        exe.display().to_string().replace('\'', "'\\''")
    );
    let _ = std::fs::remove_file(&wrapper);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&wrapper)?
        .write_all(script.as_bytes())?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))?;

    let manifest = serde_json::to_vec_pretty(&host_manifest(&wrapper))?;
    let dirs = match dir {
        Some(d) => vec![d],
        None => browser_host_dirs()?,
    };
    let mut written = Vec::new();
    for d in dirs {
        std::fs::create_dir_all(&d)?;
        let path = d.join(format!("{HOST_NAME}.json"));
        std::fs::write(&path, &manifest)?;
        written.push(path);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_only_the_pinned_extension_gets_the_token() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!({"type": "pair"})).unwrap();
        assert_eq!(
            u32::from_ne_bytes(buf[..4].try_into().unwrap()) as usize,
            buf.len() - 4
        );
        let mut cursor = std::io::Cursor::new(buf);
        assert_eq!(
            read_frame(&mut cursor).unwrap(),
            Some(json!({"type": "pair"}))
        );
        assert_eq!(
            read_frame(&mut cursor).unwrap(),
            None,
            "end of input ends the host"
        );

        let (state, root) = crate::test_support::test_state();
        let reply = pairing_reply(
            &state.paths,
            Some("chrome-extension://ceoaaengebmlofhfbgihcbcpbpjoemak/"),
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(
            reply["token"].as_str().unwrap(),
            crate::auth::load_or_create_owner_token(&state.paths).unwrap()
        );
        assert!(
            reply["url"]
                .as_str()
                .unwrap()
                .starts_with("http://127.0.0.1:")
        );
        for other in [
            None,
            Some("chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/"),
        ] {
            let refused = pairing_reply(&state.paths, other);
            assert_eq!(refused["ok"], false);
            assert!(refused.get("token").is_none());
        }

        let hosts = root.join("hosts");
        let written = install(&state.paths, Some(hosts.clone())).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&written[0]).unwrap()).unwrap();
        assert_eq!(manifest["name"], HOST_NAME);
        assert_eq!(
            manifest["allowed_origins"],
            json!(["chrome-extension://ceoaaengebmlofhfbgihcbcpbpjoemak/"])
        );
        let wrapper = PathBuf::from(manifest["path"].as_str().unwrap());
        assert_eq!(
            std::fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(
            std::fs::read_to_string(&wrapper)
                .unwrap()
                .contains("extension-host \"$@\"")
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

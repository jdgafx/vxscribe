use std::fs;
use std::path::PathBuf;

use vx_core::{VxError, VxResult};

/// Render and install `~/.config/systemd/user/vxscribe.service` pointing to the current binary.
pub fn install_user_unit() -> VxResult<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| VxError::Config("HOME is not set".into()))?;
    let exe = std::env::current_exe()?;
    let unit_dir = home.join(".config/systemd/user");
    fs::create_dir_all(&unit_dir)?;
    let unit_path = unit_dir.join("vxscribe.service");

    let unit_body = format!(
        r#"[Unit]
Description=Universal VXScribe — Botless Meeting Scribe Daemon
After=graphical-session.target pipewire-pulse.service
Wants=pipewire-pulse.service

[Service]
Type=simple
ExecStart={} serve
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
"#,
        exe.display()
    );

    fs::write(&unit_path, unit_body)?;
    Ok(unit_path)
}

use std::fs;
use std::path::{Path, PathBuf};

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
    fs::write(&unit_path, render_user_unit(&exe))?;
    Ok(unit_path)
}

/// Quoted `ExecStart` so a binary path with spaces still works; `%` is systemd's specifier char.
pub fn render_user_unit(exe: &Path) -> String {
    format!(
        r#"[Unit]
Description=Universal VXScribe — Botless Meeting Scribe Daemon
After=graphical-session.target pipewire-pulse.service
Wants=pipewire-pulse.service

[Service]
Type=simple
ExecStart="{}" serve
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
"#,
        exe.display().to_string().replace('%', "%%")
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn unit_points_at_binary() {
        let unit = super::render_user_unit(std::path::Path::new("/opt/vx 1/vxscribe"));
        assert!(unit.contains("ExecStart=\"/opt/vx 1/vxscribe\" serve"));
        assert!(unit.contains("WantedBy=default.target"));
    }
}

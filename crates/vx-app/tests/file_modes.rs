//! The daemon keeps meeting data owner-only even under a group-friendly session umask.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn data_dirs_and_database_are_owner_only_under_a_loose_umask() {
    let home = std::env::temp_dir().join(format!("vx-modes-{}", std::process::id()));
    let data = home.join("data/universal-vxscribe");
    // An install made by an older build under umask 0002.
    std::fs::create_dir_all(&data).unwrap();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o775)).unwrap();

    let status = Command::new("sh")
        .args(["-c", "umask 0002 && exec \"$0\" doctor"])
        .arg(env!("CARGO_BIN_EXE_vxscribe"))
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env_remove("DEEPGRAM_API_KEY")
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());

    assert_eq!(mode(&data), 0o700, "existing data dir");
    assert_eq!(mode(&data.join("recordings")), 0o700, "new recordings dir");
    assert_eq!(mode(&home.join("state/universal-vxscribe")), 0o700);
    assert_eq!(mode(&data.join("vxscribe.db")), 0o600, "database");
    let _ = std::fs::remove_dir_all(home);
}

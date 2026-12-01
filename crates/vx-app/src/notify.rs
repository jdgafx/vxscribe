//! Desktop notification popups (KDE Plasma / freedesktop `org.freedesktop.Notifications` via
//! `notify-send`). Never blocks capture and never aborts a recording if the bus is absent.

use std::path::Path;

use tokio::process::Command;

/// Details shown in the instant on-screen toast when recording begins.
#[derive(Debug, Clone)]
pub struct RecordingToast<'a> {
    pub title: &'a str,
    pub trigger: &'a str,
    pub engine_label: &'a str,
    pub target_path: &'a Path,
    pub transcripts_dir: &'a Path,
    pub think_out_loud: bool,
}

/// Format `(summary, body)` for a recording-started toast popup.
pub fn format_recording_started(info: &RecordingToast<'_>) -> (String, String) {
    let summary = if info.think_out_loud {
        "VX Scribe Think Out Loud Started"
    } else {
        "VX Scribe Recording Started"
    };
    let body = format!(
        "{} ({})\nSource: {}\nSaving to: {}\nTranscripts: {}",
        info.title,
        info.engine_label,
        info.trigger,
        info.target_path.display(),
        info.transcripts_dir.display(),
    );
    (summary.to_owned(), body)
}

fn notifications_disabled() -> bool {
    if std::env::var_os("VXSCRIBE_NO_NOTIFY").is_some_and(|v| v == "1") {
        return true;
    }
    if cfg!(test) && std::env::var_os("VXSCRIBE_ALLOW_TEST_NOTIFY").is_none_or(|v| v != "1") {
        return true;
    }
    std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|v| v.is_empty())
}

/// Send a non-blocking desktop notification via `notify-send`.
pub fn send_async(summary: impl Into<String>, body: impl Into<String>, icon: &'static str) {
    if notifications_disabled() {
        return;
    }
    let summary = summary.into();
    let body = body.into();
    tokio::spawn(async move {
        if let Err(err) = send_notify_send(&summary, &body, icon).await {
            tracing::debug!(error = %err, "desktop notification not shown");
        }
    });
}

/// Send a desktop notification immediately (used by tests and explicit callers).
pub async fn send_notify_send(summary: &str, body: &str, icon: &str) -> Result<(), String> {
    let output = Command::new("notify-send")
        .arg("--app-name=VX Scribe")
        .arg(format!("--icon={icon}"))
        .arg("--urgency=normal")
        .arg("--expire-time=6500")
        .arg("--")
        .arg(summary)
        .arg(body)
        .output()
        .await
        .map_err(|e| format!("notify-send spawn failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "notify-send exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

/// Instant popup when any recording begins.
pub fn notify_recording_started(info: &RecordingToast<'_>) {
    let (summary, body) = format_recording_started(info);
    send_async(summary, body, "media-record");
}

/// Popup when an auto-detected meeting stops and begins local transcription.
pub fn notify_auto_stopped(title: &str, transcripts_dir: &Path) {
    send_async(
        "VX Scribe Meeting Ended — Transcribing",
        format!(
            "{title}\nAuto-Transcribing with Free Local Whisper.\nTranscripts: {}",
            transcripts_dir.display()
        ),
        "audio-input-microphone",
    );
}

/// Popup when Auto-Record Meetings is toggled from the tray or UI.
pub fn notify_auto_record_toggled(enabled: bool) {
    let (summary, body, icon) = if enabled {
        (
            "VX Scribe Auto-Record: ON",
            "Live meetings (Zoom, Meet, Teams, Webex, NHEP) will record & transcribe locally automatically.",
            "checkmark",
        )
    } else {
        (
            "VX Scribe Auto-Record: OFF",
            "Automatic meeting detection paused. Use Start Recording anytime.",
            "audio-input-microphone",
        )
    };
    send_async(summary, body, icon);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn recording_toast_includes_engine_source_and_target_paths() {
        let target = PathBuf::from("/home/chris2/.local/share/universal-vxscribe/recordings/abc.ogg");
        let transcripts = PathBuf::from("/home/chris2/.local/share/universal-vxscribe/meetings");
        let (summary, body) = format_recording_started(&RecordingToast {
            title: "Google Meet — NHEP Sync",
            trigger: "Auto-Detected: Google Meet",
            engine_label: "Auto-Transcribe • Free Local",
            target_path: &target,
            transcripts_dir: &transcripts,
            think_out_loud: false,
        });
        assert_eq!(summary, "VX Scribe Recording Started");
        assert!(body.contains("Auto-Transcribe • Free Local"), "{body}");
        assert!(body.contains("Source: Auto-Detected: Google Meet"), "{body}");
        assert!(body.contains("Saving to: /home/chris2/.local/share/universal-vxscribe/recordings/abc.ogg"), "{body}");
        assert!(body.contains("Transcripts: /home/chris2/.local/share/universal-vxscribe/meetings"), "{body}");
    }

    #[test]
    fn think_out_loud_toast_uses_think_summary() {
        let target = PathBuf::from("/tmp/rec.ogg");
        let transcripts = PathBuf::from("/tmp/meetings");
        let (summary, body) = format_recording_started(&RecordingToast {
            title: "Think out loud",
            trigger: "1-Click Tray",
            engine_label: "Auto-Transcribe • Free Local",
            target_path: &target,
            transcripts_dir: &transcripts,
            think_out_loud: true,
        });
        assert_eq!(summary, "VX Scribe Think Out Loud Started");
        assert!(body.contains("1-Click Tray"), "{body}");
    }
}

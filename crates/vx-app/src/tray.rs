use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ksni::TrayMethods;
use vx_core::{MeetingRecord, MeetingStatus, VxError, VxResult};

use crate::recording;
use crate::server::AppState;

/// Pure-D-Bus KDE StatusNotifierItem tray icon (`ksni` over `zbus`, zero `libdbus-dev` needed).
pub struct VxTray {
    pub ui_url: String,
    pub recording: bool,
    /// What the hover tooltip and the item's Title say; refreshed by the sync loop.
    pub status: TrayStatus,
    state: Arc<AppState>,
    runtime: tokio::runtime::Handle,
}

impl VxTray {
    fn toggle_recording(&mut self) {
        let state = self.state.clone();
        let was_recording = self.recording;
        self.runtime.spawn(async move {
            let result = if was_recording {
                recording::stop_recording(&state).await.map(|_| ())
            } else {
                recording::start_recording(&state).await.map(|_| ())
            };
            if let Err(err) = result {
                tracing::warn!(error = %err, "tray record toggle failed");
            }
        });
    }

    /// One click: start a microphone-only "Think out loud" session (Stop Recording ends it).
    fn start_think(&mut self) {
        let state = self.state.clone();
        self.runtime.spawn(async move {
            if let Err(err) = recording::start_think_out_loud(&state).await {
                tracing::warn!(error = %err, "tray think-out-loud start failed");
            }
        });
    }

    // shortcut: shells out to xdg-open (desktop launcher, not a media tool); swap for the
    // org.freedesktop.portal.OpenURI D-Bus call if zbus becomes a direct dependency.
    fn open_dashboard(&mut self) {
        open_dashboard(&self.state.paths, &self.ui_url, &self.state.owner_token);
    }
}

/// Open the UI signed in as the owner, via the 0600 forwarding page (the token never goes on a
/// command line).
pub fn open_dashboard(paths: &vx_core::XdgPaths, ui_url: &str, owner_token: &str) {
    let page = match crate::auth::write_open_page(paths, ui_url, owner_token) {
        Ok(page) => page,
        Err(err) => return tracing::warn!(error = %err, "cannot write the dashboard launch page"),
    };
    if let Err(err) = std::process::Command::new("xdg-open").arg(page).spawn() {
        tracing::warn!(error = %err, "xdg-open unavailable");
    }
}

impl ksni::Tray for VxTray {
    fn id(&self) -> String {
        "universal-vxscribe".into()
    }

    // No theme icon name: the tray draws VXScribe's own bundled mark (`assets/tray/*.svg`), so it
    // looks the same on every computer and never like a screen recorder's red dot.
    fn icon_name(&self) -> String {
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        tray_icons(self.recording)
    }

    // Same text as the tooltip's title, for trays that show only the Title.
    fn title(&self) -> String {
        self.status.title.clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.status.title.clone(),
            description: self.status.body.clone(),
            ..Default::default()
        }
    }

    // Left click opens the dashboard; record/stop stays an explicit menu choice.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.open_dashboard();
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        let mut items: Vec<ksni::MenuItem<Self>> = vec![
            StandardItem {
                label: if self.recording {
                    "Stop Recording".into()
                } else {
                    "Start Recording".into()
                },
                icon_name: if self.recording {
                    "media-playback-stop".into()
                } else {
                    "media-record".into()
                },
                activate: Box::new(|tray: &mut Self| tray.toggle_recording()),
                ..Default::default()
            }
            .into(),
        ];
        if !self.recording {
            items.push(
                StandardItem {
                    label: "Think Out Loud (mic only)".into(),
                    icon_name: "audio-input-microphone".into(),
                    activate: Box::new(|tray: &mut Self| tray.start_think()),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.extend([
            StandardItem {
                label: "Open VXScribe Dashboard".into(),
                activate: Box::new(|tray: &mut Self| tray.open_dashboard()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|tray: &mut Self| {
                    let state = tray.state.clone();
                    tray.runtime.spawn(async move {
                        recording::finalize_active_recording(&state).await;
                        std::process::exit(0);
                    });
                }),
                ..Default::default()
            }
            .into(),
        ]);
        items
    }
}

/// VXScribe's mark at tray sizes, rendered from `assets/tray/vxscribe-{idle,recording}.svg` to
/// raw RGBA (straight alpha); recording is a bright tile with tall bars, so the two states differ
/// in brightness and shape, not only colour.
pub fn tray_icons(recording: bool) -> Vec<ksni::Icon> {
    macro_rules! set {
        ($state:literal) => {
            [
                (
                    16,
                    &include_bytes!(concat!("../assets/tray/vxscribe-", $state, "-16.rgba"))[..],
                ),
                (
                    22,
                    &include_bytes!(concat!("../assets/tray/vxscribe-", $state, "-22.rgba"))[..],
                ),
                (
                    24,
                    &include_bytes!(concat!("../assets/tray/vxscribe-", $state, "-24.rgba"))[..],
                ),
                (
                    32,
                    &include_bytes!(concat!("../assets/tray/vxscribe-", $state, "-32.rgba"))[..],
                ),
                (
                    48,
                    &include_bytes!(concat!("../assets/tray/vxscribe-", $state, "-48.rgba"))[..],
                ),
                (
                    64,
                    &include_bytes!(concat!("../assets/tray/vxscribe-", $state, "-64.rgba"))[..],
                ),
            ]
        };
    }
    let sizes = if recording {
        set!("recording")
    } else {
        set!("idle")
    };
    sizes
        .into_iter()
        .map(|(size, rgba)| ksni::Icon {
            width: size,
            height: size,
            // StatusNotifierItem wants ARGB32 in network byte order.
            data: rgba
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|&[r, g, b, a]| [a, r, g, b])
                .collect(),
        })
        .collect()
}

/// Whether a capture is running, and the hover text for the app's state right now.
async fn current_status(state: &AppState) -> (bool, TrayStatus) {
    let recording = state.capturer.active_session().await.is_some();
    let auto = state.config.read().is_ok_and(|c| c.auto_detect_meetings);
    let meetings = state.db.list_meetings(20).unwrap_or_default();
    (
        recording,
        tray_status(auto, recording, &meetings, Utc::now()),
    )
}

/// The tray's hover text: a one-line title and a short body, in plain words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayStatus {
    pub title: String,
    pub body: String,
}

/// What VXScribe is doing now, from the state it really has: the active capture, the newest
/// meetings (newest first, as `Database::list_meetings` returns them) and the auto-detect switch.
pub fn tray_status(
    auto_detect: bool,
    recording: bool,
    meetings: &[MeetingRecord],
    now: DateTime<Utc>,
) -> TrayStatus {
    let at = |t: &DateTime<Utc>| t.with_timezone(&chrono::Local).format("%H:%M").to_string();
    let idle = if auto_detect {
        "idle, listening for meetings (mic not in use)"
    } else {
        "auto-detect off, records only when you press Start (mic not in use)"
    };
    let mut idle_body = idle.to_owned();
    idle_body[..1].make_ascii_uppercase();
    let status = |title: String, body: String| TrayStatus {
        title: format!("VXScribe: {title}"),
        body,
    };
    if recording {
        let current = meetings
            .iter()
            .find(|m| m.status == MeetingStatus::Recording);
        let secs = current.map_or(0, |m| (now - m.started_at).num_seconds().max(0) / 5 * 5);
        let what = current.map(|m| short_title(&m.title)).unwrap_or_default();
        let what = if what.is_empty() || what == "Recording" {
            String::new()
        } else {
            format!(" {what}")
        };
        let since = current.map(|m| at(&m.started_at)).unwrap_or_default();
        return status(
            format!("recording{what}, {}:{:02}", secs / 60, secs % 60),
            format!("Microphone and speaker sound are being recorded since {since}."),
        );
    }
    if let Some(m) = meetings.iter().find(|m| {
        m.error_message
            .as_deref()
            // "Waiting for a ..." is how notes written before 2026-11-29 say it.
            .is_some_and(|e| e.starts_with("Waiting for the ") || e.starts_with("Waiting for a "))
            && m.status != MeetingStatus::Failed
            && m.status != MeetingStatus::Completed
    }) {
        let why = m.error_message.clone().unwrap_or_default();
        return status(
            format!("needs attention: {}", clip(&why)),
            format!("\"{}\". {idle_body}.", short_title(&m.title)),
        );
    }
    if let Some(m) = meetings.iter().find(|m| {
        matches!(
            m.status,
            MeetingStatus::Captured
                | MeetingStatus::Transcribing
                | MeetingStatus::Summarizing
                | MeetingStatus::Publishing
        )
    }) {
        let doing = match m.status {
            MeetingStatus::Captured => "waiting to transcribe",
            MeetingStatus::Transcribing => "transcribing",
            MeetingStatus::Summarizing => "writing notes for",
            _ => "uploading to Drive:",
        };
        return status(
            format!("{doing} \"{}\" …", short_title(&m.title)),
            format!("{idle_body}."),
        );
    }
    match meetings.iter().find(|m| {
        matches!(
            m.status,
            MeetingStatus::Completed | MeetingStatus::Failed | MeetingStatus::NoSpeech
        )
    }) {
        // Nothing to act on: a recording with no words in it leaves the tray idle.
        Some(m) if m.status == MeetingStatus::NoSpeech => status(
            idle.into(),
            format!(
                "Last recording ({}) had no speech in it.",
                at(&m.updated_at)
            ),
        ),
        Some(m)
            if m.status == MeetingStatus::Failed
                || m.error_message
                    .as_deref()
                    .is_some_and(|e| e.starts_with("Delete did not finish")) =>
        {
            let why = m
                .error_message
                .clone()
                .unwrap_or_else(|| "it failed".into());
            status(
                format!("needs attention: {}", clip(&why)),
                format!(
                    "\"{}\" ({}). Open the dashboard to retry or delete it. {idle_body}.",
                    short_title(&m.title),
                    at(&m.updated_at)
                ),
            )
        }
        Some(m) if m.drive_folder_url.is_some() => status(
            format!("last meeting saved to Drive at {}", at(&m.updated_at)),
            format!("\"{}\". {idle_body}.", short_title(&m.title)),
        ),
        Some(m) => status(
            format!(
                "last meeting saved on this computer only, at {}",
                at(&m.updated_at)
            ),
            format!(
                "\"{}\": {} {idle_body}.",
                short_title(&m.title),
                m.error_message.clone().unwrap_or_default()
            ),
        ),
        None => status(idle.into(), String::new()),
    }
}

/// "Google Chrome meeting 2026-11-25 16:47 UTC" reads "Google Chrome meeting".
/// A meeting title without the `YYYY-MM-DD HH:MM UTC` stamp a default title ends with.
fn short_title(title: &str) -> String {
    let title = title.trim();
    if let Some(rest) = title.strip_suffix(" UTC")
        && let Some(split) = rest.len().checked_sub(16)
        && rest.is_char_boundary(split)
    {
        let (head, stamp) = rest.split_at(split);
        if chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d %H:%M").is_ok() {
            return head.trim().to_owned();
        }
    }
    title.to_owned()
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(140) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_owned(),
    }
}

/// Register the tray and keep its icon in sync with recordings started from the UI or phone.
pub async fn spawn_kde_tray(ui_url: String, state: Arc<AppState>) -> VxResult<()> {
    let tray = VxTray {
        ui_url,
        recording: false,
        status: TrayStatus::default(),
        state: state.clone(),
        runtime: tokio::runtime::Handle::current(),
    };
    let handle = tray
        .spawn()
        .await
        .map_err(|e| VxError::Config(format!("failed to register KDE tray icon: {e}")))?;

    tokio::spawn(async move {
        let mut last = None;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            let now = current_status(&state).await;
            if last.as_ref() != Some(&now) {
                let (recording, status) = now.clone();
                if handle
                    .update(|t| {
                        t.recording = recording;
                        t.status = status;
                    })
                    .await
                    .is_none()
                {
                    break;
                }
                last = Some(now);
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ksni::Tray;

    /// What the 1 s sync loop in `spawn_kde_tray` sets.
    async fn sync(tray: &mut VxTray) {
        tray.recording = tray.state.capturer.active_session().await.is_some();
    }

    #[test]
    fn short_title_drops_the_default_stamp_at_any_hour() {
        // Splitting at the last " 20" cut "… 20:15 UTC" at the hour instead of the date.
        for hour in ["00", "09", "20", "23"] {
            assert_eq!(
                short_title(&format!("Recording 2026-11-27 {hour}:15 UTC")),
                "Recording"
            );
        }
        assert_eq!(short_title("Zoom call 2026-01-02 20:00 UTC"), "Zoom call");
        assert_eq!(short_title("Budget 2026 review"), "Budget 2026 review");
        assert_eq!(short_title("Ends in UTC"), "Ends in UTC");
        assert_eq!(short_title("Café 2026-11-27 20:20 UTC"), "Café");
    }

    #[tokio::test]
    async fn the_tray_shows_the_recording_mark_while_recording_and_the_idle_mark_after() {
        let (state, _root) = crate::test_support::test_state();
        let mut tray = VxTray {
            ui_url: String::new(),
            recording: false,
            status: TrayStatus::default(),
            state: state.clone(),
            runtime: tokio::runtime::Handle::current(),
        };
        let data = |icons: Vec<ksni::Icon>| icons.into_iter().map(|i| i.data).collect::<Vec<_>>();
        assert_eq!(tray.icon_name(), "", "no theme icon such as media-record");
        assert_eq!(data(tray.icon_pixmap()), data(tray_icons(false)));

        let id = recording::start_recording(&state).await.unwrap();
        sync(&mut tray).await;
        assert_eq!(data(tray.icon_pixmap()), data(tray_icons(true)));

        recording::stop_recording(&state).await.unwrap();
        sync(&mut tray).await;
        assert_eq!(
            data(tray.icon_pixmap()),
            data(tray_icons(false)),
            "after {id}"
        );

        let (idle, rec) = (tray_icons(false), tray_icons(true));
        let sizes = |icons: &[ksni::Icon]| icons.iter().map(|i| i.width).collect::<Vec<_>>();
        assert_eq!(sizes(&idle), [16, 22, 24, 32, 48, 64]);
        assert_eq!(sizes(&rec), sizes(&idle));
        for icon in idle.iter().chain(&rec) {
            assert_eq!(icon.data.len(), (icon.width * icon.height * 4) as usize);
        }
        // Inside the 22 px tile (ARGB): idle is dark, recording bright, so it reads without colour.
        let shade = |icon: &ksni::Icon| {
            let p = ((icon.height / 2) * icon.width + 3) as usize * 4;
            icon.data[p + 1..p + 4]
                .iter()
                .map(|&c| u32::from(c))
                .sum::<u32>()
        };
        assert!(shade(&idle[1]) < 150, "idle tile should be dark");
        assert!(shade(&rec[1]) > 400, "recording tile should be bright");
    }

    #[tokio::test]
    async fn the_tooltip_always_says_what_vxscribe_is_doing() {
        let (state, _root) = crate::test_support::test_state();
        let mut tray = VxTray {
            ui_url: String::new(),
            recording: false,
            status: TrayStatus::default(),
            state: state.clone(),
            runtime: tokio::runtime::Handle::current(),
        };
        let said = |tray: &mut VxTray, (recording, status): (bool, TrayStatus)| {
            tray.recording = recording;
            tray.status = status;
            let tip = tray.tool_tip();
            assert_eq!(tray.title(), tip.title, "Title matches the tooltip");
            format!("{} | {}", tip.title, tip.description)
        };
        state.config.write().unwrap().auto_detect_meetings = true;
        let idle = said(&mut tray, current_status(&state).await);
        assert!(
            idle.starts_with("VXScribe: idle, listening for meetings (mic not in use)"),
            "{idle}"
        );

        recording::start_recording(&state).await.unwrap();
        let rec = said(&mut tray, current_status(&state).await);
        assert!(
            rec.starts_with("VXScribe: recording, 0:00") && rec.contains("being recorded since"),
            "{rec}"
        );

        let mut m = recording::stop_recording(&state).await.unwrap();
        m.title = "Weekly sync".into();
        state.db.upsert_meeting(&m).unwrap();
        let queued = said(&mut tray, current_status(&state).await);
        assert!(
            queued.starts_with("VXScribe: waiting to transcribe \"Weekly sync\""),
            "{queued}"
        );

        m.status = MeetingStatus::Publishing;
        state.db.upsert_meeting(&m).unwrap();
        let up = said(&mut tray, current_status(&state).await);
        assert!(
            up.starts_with("VXScribe: uploading to Drive: \"Weekly sync\""),
            "{up}"
        );

        m.status = MeetingStatus::Completed;
        m.drive_folder_url = Some("https://drive.google.com/drive/folders/x".into());
        state.db.upsert_meeting(&m).unwrap();
        let saved = said(&mut tray, current_status(&state).await);
        assert!(
            saved.starts_with("VXScribe: last meeting saved to Drive at "),
            "{saved}"
        );

        m.status = MeetingStatus::NoSpeech;
        m.error_message = Some("No speech was heard in this recording.".into());
        state.db.upsert_meeting(&m).unwrap();
        let silent = said(&mut tray, current_status(&state).await);
        assert!(
            silent.starts_with("VXScribe: idle, listening for meetings (mic not in use)")
                && silent.contains("had no speech in it"),
            "no speech is not something to act on: {silent}"
        );

        for note in [
            "Waiting for the OpenRouter API key (API key is not configured). Add it in Settings › Providers; this meeting continues by itself once it is saved.",
            "Waiting for a Openrouter key (API key is not configured). Add it in Settings › Providers; this meeting continues by itself once it is saved.",
        ] {
            m.status = MeetingStatus::Summarizing;
            m.error_message = Some(note.into());
            state.db.upsert_meeting(&m).unwrap();
            let waiting = said(&mut tray, current_status(&state).await);
            assert!(
                waiting.starts_with("VXScribe: needs attention: Waiting for"),
                "a meeting parked for a key is called out: {waiting}"
            );
        }

        m.status = MeetingStatus::Failed;
        m.error_message = Some("provider deepgram request failed: HTTP 401".into());
        state.db.upsert_meeting(&m).unwrap();
        let failed = said(&mut tray, current_status(&state).await);
        assert!(
            failed.starts_with(
                "VXScribe: needs attention: provider deepgram request failed: HTTP 401"
            ),
            "{failed}"
        );

        state.db.delete_meeting(m.id).ok();
        state.config.write().unwrap().auto_detect_meetings = false;
        let off = said(&mut tray, current_status(&state).await);
        assert!(off.starts_with("VXScribe: auto-detect off"), "{off}");
    }
}

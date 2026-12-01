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
    /// The daemon's own recorder is capturing (the menu then offers Stop Recording).
    pub recording: bool,
    /// Whether Auto-Record Meetings is toggled ON (synced with Dashboard & Extension).
    pub auto_detect: bool,
    /// Which mark the tray shows: idle, recording (also from the extension or a phone), processing.
    pub mark: TrayMark,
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
                recording::start_recording_local(&state, "1-Click Tray")
                    .await
                    .map(|_| ())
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
            if let Err(err) =
                recording::start_think_out_loud_local(&state, "Think Out Loud (1-Click Tray)")
                    .await
            {
                tracing::warn!(error = %err, "tray think-out-loud start failed");
            }
        });
    }

    /// One click: toggle Auto-Record Meetings ON / OFF and persist to config.json.
    fn toggle_auto_detect(&mut self) {
        let state = self.state.clone();
        let next = !self.auto_detect;
        self.auto_detect = next;
        self.runtime.spawn(async move {
            match crate::settings::set_auto_detect_meetings(&state, next).await {
                Ok(on) => crate::notify::notify_auto_record_toggled(on),
                Err(err) => tracing::warn!(error = %err, "tray auto-record toggle failed"),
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
        tray_icons(self.mark)
    }

    // Always Active: Plasma keeps an Active item in the panel's visible area (a Passive one goes
    // under the arrow), unless the user moved it there in the system tray settings.
    fn status(&self) -> ksni::Status {
        ksni::Status::Active
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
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
                label: "Open VX Scribe Dashboard".into(),
                icon_name: "go-home".into(),
                activate: Box::new(|tray: &mut Self| tray.open_dashboard()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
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
        items.push(
            StandardItem {
                label: if self.auto_detect {
                    "Auto-Record Meetings: ON".into()
                } else {
                    "Auto-Record Meetings: OFF".into()
                },
                icon_name: if self.auto_detect {
                    "checkmark".into()
                } else {
                    "automated-tasks".into()
                },
                activate: Box::new(|tray: &mut Self| tray.toggle_auto_detect()),
                ..Default::default()
            }
            .into(),
        );
        items.extend([
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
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

/// The tray's three marks (NewDawn.ai ND-DS colours, `assets/tray/vxscribe-<state>.svg`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrayMark {
    /// Night tile, short ember voice bars.
    #[default]
    Idle,
    /// The red mark: a red tile with tall voice bars.
    Recording,
    /// Night tile with a gold rim and three gold dots: transcribing, writing up or uploading.
    Processing,
}

/// VX Scribe's mark at tray sizes, rendered by `scripts/render-icons.mjs` from
/// `assets/tray/vxscribe-{idle,recording,processing}.svg` to raw RGBA (straight alpha). The marks
/// differ in shape as well as colour: short bars, tall bars, dots.
pub fn tray_icons(mark: TrayMark) -> Vec<ksni::Icon> {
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
    let sizes = match mark {
        TrayMark::Idle => set!("idle"),
        TrayMark::Recording => set!("recording"),
        TrayMark::Processing => set!("processing"),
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

/// What the tray shows now: whether the daemon's own recorder runs, auto-record state, the mark, the hover text.
async fn current_status(state: &AppState) -> (bool, bool, TrayMark, TrayStatus) {
    let recording = state.capturer.active_session().await.is_some();
    let think = recording && recording::active_is_think(state).await;
    let auto = state.config.read().is_ok_and(|c| c.auto_detect_meetings);
    let meetings = state.db.list_meetings(20).unwrap_or_default();
    let elsewhere: Vec<String> = state
        .live
        .recording_elsewhere()
        .iter()
        .map(|m| {
            let what = match m.mode {
                vx_providers::live::LiveMode::Meeting => "a tab and the microphone",
                vx_providers::live::LiveMode::Dictation => "dictation",
                vx_providers::live::LiveMode::Think => "Think out loud",
            };
            let client = m.client.as_deref().unwrap_or("Chrome extension");
            format!("{what} ({client})")
        })
        .collect();
    let finishing = state.live.finishing() > 0;
    let mark = tray_mark(recording || !elsewhere.is_empty(), finishing, &meetings);
    let mut status = tray_status(auto, recording, &meetings, Utc::now());
    if think {
        status.body = status.body.replace(
            "Microphone and speaker sound are",
            "Only the microphone is (Think out loud)",
        );
    }
    if !elsewhere.is_empty() {
        let list = elsewhere.join(", ");
        if recording {
            status.body = format!("{} Also recording: {list}.", status.body);
        } else {
            status = TrayStatus {
                title: format!("VXScribe: recording {list}"),
                body: format!("Stop it where it started. {}", status.body),
            };
        }
    }
    (recording, auto, mark, status)
}

/// The mark: red while anything records, gold dots while a recording is being transcribed,
/// written up or uploaded, idle otherwise.
pub fn tray_mark(recording: bool, finishing_live: bool, meetings: &[MeetingRecord]) -> TrayMark {
    if recording {
        return TrayMark::Recording;
    }
    // A meeting waiting for a key is stuck, not being worked on: the tooltip says so instead.
    let busy = meetings.iter().any(|m| {
        matches!(
            m.status,
            MeetingStatus::Captured
                | MeetingStatus::Transcribing
                | MeetingStatus::Summarizing
                | MeetingStatus::Publishing
        ) && !m
            .error_message
            .as_deref()
            .is_some_and(|e| e.starts_with("Waiting for the "))
    });
    if busy || finishing_live {
        TrayMark::Processing
    } else {
        TrayMark::Idle
    }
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
    let auto_detect = state.config.read().is_ok_and(|c| c.auto_detect_meetings);
    let tray = VxTray {
        ui_url,
        recording: false,
        auto_detect,
        mark: TrayMark::Idle,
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
                let (recording, auto_detect, mark, status) = now.clone();
                if handle
                    .update(|t| {
                        t.recording = recording;
                        t.auto_detect = auto_detect;
                        t.mark = mark;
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
        let (recording, auto_detect, mark, status) = current_status(&tray.state).await;
        tray.recording = recording;
        tray.auto_detect = auto_detect;
        tray.mark = mark;
        tray.status = status;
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
    async fn the_tray_shows_the_red_mark_while_recording_then_processing_then_idle() {
        let (state, _root) = crate::test_support::test_state();
        let mut tray = VxTray {
            ui_url: String::new(),
            recording: false,
            auto_detect: false,
            mark: TrayMark::Idle,
            status: TrayStatus::default(),
            state: state.clone(),
            runtime: tokio::runtime::Handle::current(),
        };
        let data = |icons: Vec<ksni::Icon>| icons.into_iter().map(|i| i.data).collect::<Vec<_>>();
        assert_eq!(tray.icon_name(), "", "no theme icon such as media-record");
        assert_eq!(data(tray.icon_pixmap()), data(tray_icons(TrayMark::Idle)));
        assert_eq!(tray.status(), ksni::Status::Active, "Active keeps it out from under the arrow");

        let id = recording::start_recording(&state).await.unwrap();
        sync(&mut tray).await;
        assert_eq!(tray.mark, TrayMark::Recording);
        assert_eq!(data(tray.icon_pixmap()), data(tray_icons(TrayMark::Recording)));

        // Stopped: the recording waits to be transcribed, so the tray shows it is working on it.
        let mut m = recording::stop_recording(&state).await.unwrap();
        sync(&mut tray).await;
        assert_eq!(tray.mark, TrayMark::Processing, "after {id}");
        assert_eq!(data(tray.icon_pixmap()), data(tray_icons(TrayMark::Processing)));

        // Waiting for a key: stuck, not working on it, so no processing mark.
        m.status = MeetingStatus::Summarizing;
        m.error_message = Some("Waiting for the Anthropic API key (API key is not configured).".into());
        state.db.upsert_meeting(&m).unwrap();
        sync(&mut tray).await;
        assert_eq!(tray.mark, TrayMark::Idle);
        assert!(tray.title().contains("needs attention"), "{}", tray.title());

        m.status = MeetingStatus::Completed;
        m.error_message = None;
        state.db.upsert_meeting(&m).unwrap();
        sync(&mut tray).await;
        assert_eq!(tray.mark, TrayMark::Idle);
        assert_eq!(data(tray.icon_pixmap()), data(tray_icons(TrayMark::Idle)));

        let marks = [TrayMark::Idle, TrayMark::Recording, TrayMark::Processing].map(tray_icons);
        let sizes = |icons: &[ksni::Icon]| icons.iter().map(|i| i.width).collect::<Vec<_>>();
        for icons in &marks {
            assert_eq!(sizes(icons), [16, 22, 24, 32, 48, 64]);
            for icon in icons {
                assert_eq!(icon.data.len(), (icon.width * icon.height * 4) as usize);
            }
        }
        // Inside the 22 px tile (ARGB): idle and processing are the night tile, recording is red.
        let rgb = |icon: &ksni::Icon| {
            let p = ((icon.height / 2) * icon.width + 3) as usize * 4;
            [icon.data[p + 1], icon.data[p + 2], icon.data[p + 3]].map(u32::from)
        };
        let [r, g, b] = rgb(&marks[1][1]);
        assert!(r > 140 && g < 90 && b < 90, "recording tile should be red: {r},{g},{b}");
        for dark in [&marks[0][1], &marks[2][1]] {
            assert!(rgb(dark).iter().sum::<u32>() < 120, "idle/processing tile should be dark");
        }
        // The marks differ in shape, not only colour: no two are the same picture.
        assert_ne!(data(marks[0].clone()), data(marks[2].clone()));
    }

    #[tokio::test]
    async fn the_tooltip_always_says_what_vxscribe_is_doing() {
        let (state, _root) = crate::test_support::test_state();
        let mut tray = VxTray {
            ui_url: String::new(),
            recording: false,
            auto_detect: false,
            mark: TrayMark::Idle,
            status: TrayStatus::default(),
            state: state.clone(),
            runtime: tokio::runtime::Handle::current(),
        };
        let said = |tray: &mut VxTray, (recording, auto, _mark, status): (bool, bool, TrayMark, TrayStatus)| {
            tray.recording = recording;
            tray.auto_detect = auto;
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

    #[tokio::test]
    async fn tray_menu_has_crisp_items_and_synced_auto_record_toggle() {
        let (state, root) = crate::test_support::test_state();
        let mut tray = VxTray {
            ui_url: String::new(),
            recording: false,
            auto_detect: false,
            mark: TrayMark::Idle,
            status: TrayStatus::default(),
            state: state.clone(),
            runtime: tokio::runtime::Handle::current(),
        };
        let labels = |t: &VxTray| {
            t.menu()
                .into_iter()
                .filter_map(|item| match item {
                    ksni::MenuItem::Standard(s) => Some(s.label),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            labels(&tray),
            vec![
                "Open VX Scribe Dashboard",
                "Start Recording",
                "Think Out Loud (mic only)",
                "Auto-Record Meetings: OFF",
                "Quit",
            ]
        );
        crate::settings::set_auto_detect_meetings(&state, true)
            .await
            .unwrap();
        sync(&mut tray).await;
        assert!(tray.auto_detect);
        assert_eq!(
            labels(&tray),
            vec![
                "Open VX Scribe Dashboard",
                "Start Recording",
                "Think Out Loud (mic only)",
                "Auto-Record Meetings: ON",
                "Quit",
            ]
        );
        let disk = vx_core::AppConfig::load_or_default(&state.paths).unwrap();
        assert!(disk.auto_detect_meetings);
        let _ = std::fs::remove_dir_all(root);
    }
}

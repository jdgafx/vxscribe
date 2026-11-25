use std::sync::Arc;
use std::time::Duration;

use ksni::TrayMethods;
use vx_core::{VxError, VxResult};

use crate::recording;
use crate::server::AppState;

/// Pure-D-Bus KDE StatusNotifierItem tray icon (`ksni` over `zbus`, zero `libdbus-dev` needed).
pub struct VxTray {
    pub ui_url: String,
    pub recording: bool,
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

    fn icon_name(&self) -> String {
        if self.recording {
            "media-record".into()
        } else {
            "audio-input-microphone".into()
        }
    }

    fn title(&self) -> String {
        if self.recording {
            "Universal VXScribe (Recording)".into()
        } else {
            "Universal VXScribe".into()
        }
    }

    // Left click opens the dashboard; record/stop stays an explicit menu choice.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.open_dashboard();
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        vec![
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
        ]
    }
}

/// Register the tray and keep its icon in sync with recordings started from the UI or phone.
pub async fn spawn_kde_tray(ui_url: String, state: Arc<AppState>) -> VxResult<()> {
    let tray = VxTray {
        ui_url,
        recording: false,
        state: state.clone(),
        runtime: tokio::runtime::Handle::current(),
    };
    let handle = tray
        .spawn()
        .await
        .map_err(|e| VxError::Config(format!("failed to register KDE tray icon: {e}")))?;

    tokio::spawn(async move {
        let mut last = false;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            let now = state.capturer.active_session().await.is_some();
            if now != last {
                if handle.update(|t| t.recording = now).await.is_none() {
                    break;
                }
                last = now;
            }
        }
    });
    Ok(())
}

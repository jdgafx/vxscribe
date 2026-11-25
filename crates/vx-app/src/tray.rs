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

    // No theme icon name: the tray draws VXScribe's own bundled mark (`assets/tray/*.svg`), so it
    // looks the same on every computer and never like a screen recorder's red dot.
    fn icon_name(&self) -> String {
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        tray_icons(self.recording)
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

#[cfg(test)]
mod tests {
    use super::*;
    use ksni::Tray;

    /// What the 1 s sync loop in `spawn_kde_tray` sets.
    async fn sync(tray: &mut VxTray) {
        tray.recording = tray.state.capturer.active_session().await.is_some();
    }

    #[tokio::test]
    async fn the_tray_shows_the_recording_mark_while_recording_and_the_idle_mark_after() {
        let (state, _root) = crate::test_support::test_state();
        let mut tray = VxTray {
            ui_url: String::new(),
            recording: false,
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
}

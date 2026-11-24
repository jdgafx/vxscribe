use ksni::TrayMethods;
use vx_core::{VxError, VxResult};

/// Pure-D-Bus KDE StatusNotifierItem tray icon (`ksni` over `zbus`, zero `libdbus-dev` needed).
/// Worker 4 expands dynamic recording state icons, Start/Stop Recording toggle, and quick Drive links.
pub struct VxTray {
    pub ui_url: String,
    pub recording: bool,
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

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        vec![
            StandardItem {
                label: "Open VXScribe Dashboard".into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = std::process::Command::new("xdg-open")
                        .arg(&tray.ui_url)
                        .spawn();
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|_| std::process::exit(0)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub async fn spawn_kde_tray(ui_url: String) -> VxResult<ksni::Handle<VxTray>> {
    let tray = VxTray {
        ui_url,
        recording: false,
    };
    tray.spawn()
        .await
        .map_err(|e| VxError::Config(format!("failed to register KDE tray icon: {e}")))
}

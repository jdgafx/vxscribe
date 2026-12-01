//! Main `vxscribe` desktop daemon, embedded PWA/SPA server (`axum` + `rust-embed`),
//! 256-bit QR companion pairing, pure-D-Bus KDE StatusNotifierItem tray (`ksni`),
//! systemd user service installer, and private Android APK distribution (`/download/vxscribe.apk`).

pub mod accounts;
pub mod auth;
pub mod autodetect;
pub mod extension_host;
pub mod live;
pub mod meetings;
pub mod notify;
pub mod pairing;
pub mod pipeline;
pub mod recording;
pub mod server;
pub mod settings;
pub mod systemd;
pub mod transcript_export;
pub mod tray;

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "../build_check.rs"]
mod build_check;

#[cfg(test)]
mod build_check_tests {
    use super::build_check::release_refusal;

    fn env<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
        |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn a_release_build_without_the_google_sign_in_app_is_refused() {
        let why = release_refusal("release", env(&[("VXSCRIBE_GOOGLE_CLIENT_ID", "id")]))
            .expect("refused");
        assert!(
            why.contains("VXSCRIBE_GOOGLE_CLIENT_SECRET")
                && why.contains("VXSCRIBE_ALLOW_NO_GOOGLE"),
            "{why}"
        );
        assert!(
            release_refusal(
                "release",
                env(&[
                    ("VXSCRIBE_GOOGLE_CLIENT_ID", " "),
                    ("VXSCRIBE_GOOGLE_CLIENT_SECRET", "s")
                ])
            )
            .is_some()
        );
        let both = [
            ("VXSCRIBE_GOOGLE_CLIENT_ID", "id"),
            ("VXSCRIBE_GOOGLE_CLIENT_SECRET", "s"),
        ];
        assert!(release_refusal("release", env(&both)).is_none());
        assert!(release_refusal("release", env(&[("VXSCRIBE_ALLOW_NO_GOOGLE", "1")])).is_none());
        assert!(
            release_refusal("debug", env(&[])).is_none(),
            "dev builds and tests still build"
        );
    }
}

//! Main `vxscribe` desktop daemon, embedded PWA/SPA server (`axum` + `rust-embed`),
//! 256-bit QR companion pairing, pure-D-Bus KDE StatusNotifierItem tray (`ksni`),
//! systemd user service installer, and private Android APK distribution (`/download/vxscribe.apk`).

pub mod accounts;
pub mod auth;
pub mod autodetect;
pub mod meetings;
pub mod pairing;
pub mod pipeline;
pub mod recording;
pub mod server;
pub mod settings;
pub mod systemd;
pub mod tray;

#[cfg(test)]
pub(crate) mod test_support;

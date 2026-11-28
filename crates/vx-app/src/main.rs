use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use vx_audio::{BotlessMeetingDetector, NativeAudioCapturer, PulseRuntimeProbe};
use vx_core::{AppConfig, Database, SecretStore, XdgPaths, discover_deepgram_api_key};

use vx_app::server::{AppState, build_router};
use vx_app::{recording, systemd};

#[derive(Debug, Parser)]
#[command(
    name = "vxscribe",
    version,
    about = "Universal VXScribe — 100% bundled, botless meeting scribe for Linux & Android"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the local HTTP/WS server, embedded UI, and KDE tray daemon.
    Serve {
        /// Override listen address (e.g. `0.0.0.0:47821` for Tailscale/LAN Android pairing).
        #[arg(long)]
        bind: Option<String>,
        /// Phone-reachable URL embedded in pairing QR codes (e.g. `http://<tailscale-ip>:47821`).
        #[arg(long)]
        external_url: Option<String>,
        /// Run headless without starting the KDE StatusNotifierItem tray icon.
        #[arg(long)]
        no_tray: bool,
    },
    /// Verify native audio libraries, SQLite database, and Deepgram key discovery (never prints secrets).
    Doctor,
    /// Generate and install `~/.config/systemd/user/vxscribe.service`.
    InstallSystemd,
    /// Chrome native-messaging host for the VX Scribe extension (Chrome starts it; not for people).
    /// Answers one request with the daemon's URL and the owner token, only to the pinned extension.
    ExtensionHost {
        /// What Chrome passes: the calling extension's origin, and on some platforms a window id.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Register the native-messaging host with Chrome, Chromium and Brave so the extension pairs
    /// with this daemon by itself.
    InstallExtensionHost {
        /// Write the host manifest into this `NativeMessagingHosts` folder instead (e.g. a test profile).
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
    /// Open the dashboard in the browser, signed in as the desktop owner.
    Open {
        /// Print the path of the launch page (it holds the owner token; 0600) instead of opening it.
        #[arg(long)]
        print: bool,
    },
}

unsafe extern "C" {
    fn umask(mask: u32) -> u32; // mode_t is u32 on Linux
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    // Logs go to stderr: the extension host's stdout carries only native-messaging frames.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    // Recordings, transcripts, notes and the database are private whatever the session umask:
    // everything this process creates is 0600 / 0700.
    // SAFETY: umask(2) only swaps this process's file-mode creation mask; it cannot fail.
    unsafe { umask(0o077) };
    let paths = XdgPaths::resolve()?;
    paths.ensure_dirs()?;
    // Data written by an older build under a looser umask stays reachable only through these.
    for dir in [&paths.data_dir, &paths.state_dir] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }

    match cli.command.unwrap_or(Command::Serve {
        bind: None,
        external_url: None,
        no_tray: false,
    }) {
        Command::Doctor => {
            let probe = PulseRuntimeProbe::probe();
            let deepgram_source = discover_deepgram_api_key().map(|(_, src)| src);
            let db = Database::open(&paths.db_file)?;
            let recovered = db.recover_interrupted_jobs()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "config_dir": paths.config_dir,
                    "db_file": paths.db_file,
                    "audio_runtime": probe,
                    "deepgram_key_detected": deepgram_source.is_some(),
                    "deepgram_key_source": deepgram_source,
                    "recovered_interrupted_jobs": recovered,
                }))?
            );
        }
        Command::ExtensionHost { args } => {
            vx_app::extension_host::serve_one(&paths, &args)?;
        }
        Command::InstallExtensionHost { dir } => {
            for path in vx_app::extension_host::install(&paths, dir)? {
                println!("Installed extension host manifest at {}", path.display());
            }
        }
        Command::InstallSystemd => {
            let unit_path = systemd::install_user_unit()?;
            println!("Installed systemd user unit at {}", unit_path.display());
        }
        Command::Open { print } => {
            let config = AppConfig::load_or_default(&paths)?;
            let port = config.bind_addr.parse::<SocketAddr>()?.port();
            let ui_url = format!("http://127.0.0.1:{port}");
            let token = vx_app::auth::load_or_create_owner_token(&paths)?;
            if print {
                println!(
                    "{}",
                    vx_app::auth::write_open_page(&paths, &ui_url, &token)?.display()
                );
            } else {
                vx_app::tray::open_dashboard(&paths, &ui_url, &token);
            }
        }
        Command::Serve {
            bind,
            external_url,
            no_tray,
        } => {
            let mut config = AppConfig::load_or_default(&paths)?;
            let secrets = SecretStore::load(&paths)?;
            let db = Database::open(&paths.db_file)?;
            let recovered = db.recover_interrupted_jobs()?;
            if recovered > 0 {
                tracing::info!(recovered, "requeued interrupted background jobs");
            }

            if let Some(bind) = bind {
                config.bind_addr = bind; // in-memory only; pairing uses the address actually bound
            }
            if external_url.is_some() {
                config.external_base_url = external_url;
            }
            let addr: SocketAddr = config.bind_addr.parse()?;
            if !addr.ip().is_loopback() && !addr.ip().is_unspecified() {
                tracing::warn!(%addr, "not listening on loopback: the desktop UI and pairing will need 0.0.0.0");
            }
            let listener = tokio::net::TcpListener::bind(addr).await?;

            let state = Arc::new(AppState::new(
                paths,
                config,
                secrets,
                db,
                Arc::new(NativeAudioCapturer::new()),
            ));
            // A key added outside the app (environment, shell profile) shows up at start.
            vx_app::settings::wake_waiting(&state);
            let live = vx_app::live::recover(&state).await;
            if live > 0 {
                tracing::info!(
                    live,
                    "picked up unfinished live sessions from the extension"
                );
            }
            let recovered = recording::recover_interrupted_recordings(&state).await;
            if recovered > 0 {
                tracing::info!(recovered, "finalized and queued interrupted recordings");
            }

            vx_app::pipeline::Pipeline {
                state: state.clone(),
                stt: None,
                llm: None,
                calendar: None,
                drive: None,
            }
            .spawn();
            vx_app::autodetect::spawn(state.clone(), Arc::new(BotlessMeetingDetector::new()));

            if !no_tray {
                // Desktop browser must use a loopback Host to be trusted as the local owner.
                let ui_url = format!("http://127.0.0.1:{}", addr.port());
                if let Err(err) = vx_app::tray::spawn_kde_tray(ui_url, state.clone()).await {
                    tracing::warn!(error = %err, "KDE tray unavailable; continuing headless");
                }
            }

            tracing::info!(%addr, "Universal VXScribe server listening");
            let shutdown_state = state.clone();
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                shutdown_signal().await;
                tracing::info!("shutdown requested");
                recording::finalize_active_recording(&shutdown_state).await;
            })
            .await?;
        }
    }

    Ok(())
}

async fn shutdown_signal() {
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(term) => term,
        Err(err) => {
            tracing::warn!(error = %err, "SIGTERM handler unavailable; Ctrl-C only");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

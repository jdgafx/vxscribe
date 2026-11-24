use std::net::SocketAddr;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use vx_audio::{NativeAudioCapturer, PulseRuntimeProbe};
use vx_core::{AppConfig, Database, SecretStore, XdgPaths, discover_deepgram_api_key};

use vx_app::server::{AppState, build_router};
use vx_app::systemd;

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
        /// Run headless without starting the KDE StatusNotifierItem tray icon.
        #[arg(long)]
        no_tray: bool,
    },
    /// Verify native audio libraries, SQLite database, and Deepgram key discovery (never prints secrets).
    Doctor,
    /// Generate and install `~/.config/systemd/user/vxscribe.service`.
    InstallSystemd,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let paths = XdgPaths::resolve()?;
    paths.ensure_dirs()?;

    match cli.command.unwrap_or(Command::Serve {
        bind: None,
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
        Command::InstallSystemd => {
            let unit_path = systemd::install_user_unit()?;
            println!("Installed systemd user unit at {}", unit_path.display());
        }
        Command::Serve { bind, no_tray } => {
            let config = AppConfig::load_or_default(&paths)?;
            let secrets = SecretStore::load(&paths)?;
            let db = Database::open(&paths.db_file)?;
            let recovered = db.recover_interrupted_jobs()?;
            if recovered > 0 {
                tracing::info!(recovered, "requeued interrupted background jobs");
            }

            let bind_str = bind.unwrap_or_else(|| config.bind_addr.clone());
            let addr: SocketAddr = bind_str.parse()?;

            if !no_tray {
                let ui_url = format!("http://{addr}");
                if let Err(err) = vx_app::tray::spawn_kde_tray(ui_url).await {
                    tracing::warn!(error = %err, "KDE tray unavailable; continuing headless");
                }
            }

            let state = Arc::new(AppState::new(
                paths,
                config,
                secrets,
                db,
                Arc::new(NativeAudioCapturer::new()),
            ));
            let router = build_router(state);

            tracing::info!(%addr, "Universal VXScribe server listening");
            let listener = tokio::net::TcpListener::bind(addr).await?;
            axum::serve(listener, router).await?;
        }
    }

    Ok(())
}

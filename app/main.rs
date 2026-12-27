use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use clap::Parser;
use dark_scruple_node::{cli, configure_mimalloc, logging};
use tracing_subscriber::fmt::writer::BoxMakeWriter;

mod app;
mod gui;
mod line_buffer;
mod util;

use app::App;
use line_buffer::{LineBuffer, LineBufferWriter};

#[derive(Debug, Parser)]
#[command(author, version, about, long_about = None)]
struct AppCli {
    /// Use the node whose RPC server is at this URL, instead of running one.
    /// The options of the node have no effect then, except for those about
    /// logs and the data directory.
    #[arg(long)]
    rpc_url: Option<url::Url>,
    /// Directory for storing wallet data. Defaults to the data directory.
    #[arg(long)]
    wallet_dir: Option<PathBuf>,
    /// Path to a mnemonic seed phrase
    #[arg(long)]
    mnemonic_seed_phrase_path: Option<PathBuf>,
    #[command(flatten)]
    node: cli::Cli,
}

fn run_egui_app(
    line_buffer: LineBuffer,
    app: Option<App>,
) -> Result<(), eframe::Error> {
    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size(eframe::egui::vec2(1280.0, 720.0)),
        ..Default::default()
    };
    eframe::run_native(
        "Dark Scruple",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(gui::EguiApp::new(app, cc, line_buffer)))
        }),
    )
}

/// The URL of an RPC server that listens on `addr`
fn local_url(mut addr: SocketAddr) -> anyhow::Result<url::Url> {
    if addr.ip().is_unspecified() {
        addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
    }
    Ok(url::Url::parse(&format!("http://{addr}"))?)
}

fn start(
    node_config: cli::Config,
    rpc_url: Option<url::Url>,
    wallet_dir: PathBuf,
    mnemonic_seed_phrase_path: Option<PathBuf>,
) -> anyhow::Result<App> {
    let (node, runtime, node_url) = match rpc_url {
        Some(url) => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            (None, Arc::new(runtime), url)
        }
        None => {
            let url = local_url(node_config.private_rpc_addr)?;
            // The GUI stays open after fatal errors, which are logged
            let (fatal_error_tx, _fatal_error_rx) =
                futures::channel::mpsc::unbounded();
            let node = dark_scruple_node::start(node_config, fatal_error_tx)?;
            let runtime = node.runtime.clone();
            (Some(node), runtime, url)
        }
    };
    let config = app::Config {
        node_url,
        wallet_dir,
        mnemonic_seed_phrase_path,
    };
    App::new(config, runtime, node)
}

fn main() -> anyhow::Result<()> {
    configure_mimalloc();

    let AppCli {
        rpc_url,
        wallet_dir,
        mnemonic_seed_phrase_path,
        node,
    } = AppCli::parse();
    let mut config = node.get_config()?;
    config.log_level = logging::saturating_pred_level(config.log_level);
    let line_buffer = LineBuffer::default();
    let _rolling_log_guard = logging::set_tracing_subscriber(
        config.log_dir.as_deref(),
        config.log_level,
        config.log_level_file,
        Some(BoxMakeWriter::new(LineBufferWriter::from(&line_buffer))),
    )?;
    let () = config.log_all_fields("Loaded config");

    let wallet_dir = wallet_dir.unwrap_or_else(|| config.datadir.clone());
    // We want the GUI to start, even if the app fails to start.
    let app = start(config, rpc_url, wallet_dir, mnemonic_seed_phrase_path)
        .inspect_err(|err| tracing::error!("failed to start: {err:#}"))
        .ok();
    let rt = match &app {
        Some(app) => app.runtime.clone(),
        None => Arc::new(tokio::runtime::Runtime::new()?),
    };
    let _rt_guard = rt.enter();
    run_egui_app(line_buffer, app)
        .map_err(|e| anyhow::anyhow!("failed to run egui app: {e:#}"))
}

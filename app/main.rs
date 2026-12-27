use std::{net::SocketAddr, sync::Arc};

use dark_scruple_node::{app, cli::Cli, configure_mimalloc, logging};
use tracing_subscriber::fmt::writer::BoxMakeWriter;

mod gui;
mod line_buffer;
mod util;

use line_buffer::{LineBuffer, LineBufferWriter};

#[derive(Debug)]
struct EguiAppConfig {
    rpc_addr: SocketAddr,
}

fn run_egui_app(
    config: EguiAppConfig,
    line_buffer: LineBuffer,
    app: Result<crate::app::App, crate::app::Error>,
) -> Result<(), eframe::Error> {
    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size(eframe::egui::vec2(1280.0, 720.0)),
        ..Default::default()
    };
    let rpc_addr = url::Url::parse(&format!("http://{}", config.rpc_addr))
        .expect("failed to parse rpc addr");
    eframe::run_native(
        "Dark Scruple",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(gui::EguiApp::new(
                app.ok(),
                cc,
                line_buffer,
                rpc_addr,
            )))
        }),
    )
}

fn main() -> anyhow::Result<()> {
    configure_mimalloc();

    let mut config = Cli::parse_as(env!("CARGO_BIN_NAME")).get_config()?;
    config.log_level = logging::saturating_pred_level(config.log_level);
    let line_buffer = LineBuffer::default();
    let _rolling_log_guard = logging::set_tracing_subscriber(
        config.log_dir.as_deref(),
        config.log_level,
        config.log_level_file,
        Some(BoxMakeWriter::new(LineBufferWriter::from(&line_buffer))),
    )?;
    let () = config.log_all_fields("Loaded config");

    let egui_app_config = EguiAppConfig {
        rpc_addr: config.rpc_addr,
    };
    // The GUI stays open after fatal errors, which are logged
    let (fatal_error_tx, _fatal_error_rx) = futures::channel::mpsc::unbounded();
    let app = dark_scruple_node::start(config, fatal_error_tx);

    let rt = match &app {
        Ok(app) => Arc::clone(&app.runtime),
        Err(_) => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            Arc::new(rt)
        }
    };
    let _rt_guard = rt.enter();
    // We want the GUI to start, even if the app fails to start.
    run_egui_app(egui_app_config, line_buffer, app)
        .map_err(|e| anyhow::anyhow!("failed to run egui app: {e:#}"))
}

use dark_scruple_node::{cli::Cli, configure_mimalloc, logging};
use futures::StreamExt as _;
use tokio::signal::ctrl_c;

fn main() -> anyhow::Result<()> {
    configure_mimalloc();

    let config = Cli::parse_as(env!("CARGO_BIN_NAME")).get_config()?;
    let _rolling_log_guard = logging::set_tracing_subscriber(
        config.log_dir.as_deref(),
        config.log_level,
        config.log_level_file,
        None,
    )?;
    let () = config.log_all_fields("Loaded config");

    // Any task that stops leaves the node unable to make progress, so the
    // first error ends the process.
    let (fatal_error_tx, mut fatal_error_rx) =
        futures::channel::mpsc::unbounded();
    let app = dark_scruple_node::start(config, fatal_error_tx)?;

    app.runtime.block_on(async move {
        tokio::select! {
            Ok(_) = ctrl_c() => {
                tracing::info!("Shutting down due to process interruption");
                Ok(())
            }
            Some(err) = fatal_error_rx.next() => {
                Err(err.into())
            }
        }
    })
}

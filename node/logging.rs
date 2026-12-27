use std::path::Path;

use tracing_subscriber::{
    Layer, filter as tracing_filter,
    fmt::{format, writer::BoxMakeWriter},
    layer::SubscriberExt,
};

/// Saturating predecessor of a log level
pub fn saturating_pred_level(log_level: tracing::Level) -> tracing::Level {
    match log_level {
        tracing::Level::TRACE => tracing::Level::DEBUG,
        tracing::Level::DEBUG => tracing::Level::INFO,
        tracing::Level::INFO => tracing::Level::WARN,
        tracing::Level::WARN => tracing::Level::ERROR,
        tracing::Level::ERROR => tracing::Level::ERROR,
    }
}

/// The empty string target `""` can be used to set a default level.
fn targets_directive_str<'a, Targets>(targets: Targets) -> String
where
    Targets: IntoIterator<Item = (&'a str, tracing::Level)>,
{
    targets
        .into_iter()
        .map(|(target, level)| {
            let level = level.as_str().to_ascii_lowercase();
            if target.is_empty() {
                level
            } else {
                format!("{target}={level}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Must be held for the lifetime of the program in order to keep the file
/// logger alive.
pub type RollingLoggerGuard = tracing_appender::non_blocking::WorkerGuard;

/// Rolling file logger.
/// Returns a guard that must be held for the lifetime of the program in order
/// to keep the file logger alive.
fn rolling_logger<S>(
    log_dir: &Path,
    log_level: tracing::Level,
) -> anyhow::Result<(impl Layer<S>, RollingLoggerGuard)>
where
    S: tracing::Subscriber
        + for<'s> tracing_subscriber::registry::LookupSpan<'s>,
{
    const LOG_FILE_SUFFIX: &str = "log";
    let rolling_log_appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_suffix(LOG_FILE_SUFFIX)
        .build(log_dir)?;
    let (non_blocking_rolling_log_writer, rolling_log_guard) =
        tracing_appender::non_blocking(rolling_log_appender);
    let level_filter = tracing_filter::Targets::new().with_default(log_level);

    let rolling_log_layer = tracing_subscriber::fmt::layer()
        .compact()
        .with_ansi(false)
        .with_writer(non_blocking_rolling_log_writer)
        .with_filter(level_filter);
    Ok((rolling_log_layer, rolling_log_guard))
}

/// Configure loggers. Logs are also written to `capture`, if it is set.
/// If the file logger is set, returns a guard that must be held for the
/// lifetime of the program in order to keep the file logger alive.
pub fn set_tracing_subscriber(
    log_dir: Option<&Path>,
    log_level: tracing::Level,
    log_level_file: tracing::Level,
    capture: Option<BoxMakeWriter>,
) -> anyhow::Result<Option<RollingLoggerGuard>> {
    let targets_filter = {
        let default_directives_str = targets_directive_str([
            ("", saturating_pred_level(log_level)),
            ("jsonrpsee_core::tracing", log_level),
            (
                "h2::codec::framed_read",
                saturating_pred_level(saturating_pred_level(log_level)),
            ),
            (
                "h2::codec::framed_write",
                saturating_pred_level(saturating_pred_level(log_level)),
            ),
            ("dark_scruple", log_level),
            ("dark_scruple_app", log_level),
            ("dark_scruple_node", log_level),
            (
                "tower::buffer::worker",
                saturating_pred_level(saturating_pred_level(log_level)),
            ),
        ]);
        let directives_str =
            match std::env::var(tracing_filter::EnvFilter::DEFAULT_ENV) {
                Ok(env_directives) => {
                    format!("{default_directives_str},{env_directives}")
                }
                Err(std::env::VarError::NotPresent) => default_directives_str,
                Err(err) => return Err(anyhow::Error::from(err)),
            };
        tracing_filter::EnvFilter::builder().parse(directives_str)?
    };
    // Adding source location here means that the file name + line number
    // is included, in such a way that it can be clicked on from within
    // the IDE, and you're sent right to the specific line of code. Very handy!
    let stdout_format = format().with_source_location(true);
    let mut stdout_layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .event_format(stdout_format);

    let is_terminal =
        std::io::IsTerminal::is_terminal(&stdout_layer.writer()());
    stdout_layer.set_ansi(is_terminal);
    let (rolling_log_layer, rolling_log_guard) = match log_dir {
        None => (None, None),
        Some(log_dir) => {
            let (layer, guard) = rolling_logger(log_dir, log_level_file)?;
            (Some(layer), Some(guard))
        }
    };

    let capture_layer = capture.map(|writer| {
        tracing_subscriber::fmt::layer()
            .compact()
            .with_line_number(true)
            .with_ansi(false)
            .with_writer(writer)
    });
    let tracing_subscriber = tracing_subscriber::registry()
        .with(targets_filter)
        .with(stdout_layer)
        .with(capture_layer)
        .with(rolling_log_layer);
    tracing::subscriber::set_global_default(tracing_subscriber)
        .expect("setting default subscriber failed");
    Ok(rolling_log_guard)
}

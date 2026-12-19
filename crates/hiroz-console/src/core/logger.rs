use std::sync::Arc;

use tracing_subscriber::{EnvFilter, fmt, fmt::writer::BoxMakeWriter};

/// Log file used when running the interactive TUI, so log lines don't corrupt
/// the alternate-screen display.
const TUI_LOG_FILE: &str = "hiroz-console.log";

/// Default filter directives when `RUST_LOG` is unset.
///
/// `hiroz_console` must be listed explicitly: the binary target is named
/// `hiroz-console` (`[[bin]] name = "hiroz-console"`), so every `tracing::` call
/// in this crate emits under the `hiroz_console` target. A filter naming only `hiroz` and `zenoh` drops all of them,
/// which is why the host's schema-discovery and decode warnings were emitted and
/// then discarded before reaching a terminal.
pub(crate) fn default_filter(debug: bool) -> &'static str {
    if debug {
        "hiroz_console=debug,hiroz=debug,zenoh=debug"
    } else {
        "hiroz_console=info,hiroz=info,zenoh=warn"
    }
}

pub fn init_logger(json_mode: bool, debug: bool, tui: bool) {
    // Build filter from RUST_LOG environment variable or default
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter(debug)));

    // In TUI mode, stderr is the terminal that ratatui is drawing to, so any log
    // line written there bleeds over the UI. Redirect logs to a file instead.
    // In headless/export/CLI mode, stderr is fine (and useful for real-time output).
    let writer = if tui {
        match std::fs::File::create(TUI_LOG_FILE) {
            Ok(file) => {
                eprintln!("hiroz-console: logging to {TUI_LOG_FILE}");
                BoxMakeWriter::new(Arc::new(file))
            }
            Err(e) => {
                eprintln!("hiroz-console: could not open {TUI_LOG_FILE} ({e}); logging to stderr");
                BoxMakeWriter::new(std::io::stderr)
            }
        }
    } else {
        BoxMakeWriter::new(std::io::stderr)
    };

    // Logs going to a file must never emit ANSI escape codes.
    let ansi = !tui;

    if json_mode {
        // Structured JSON logs
        fmt()
            .json()
            .with_target(true)
            .with_current_span(false)
            .with_writer(writer)
            .with_ansi(false)
            .with_env_filter(filter)
            .init();
    } else {
        // Human-readable logs
        fmt()
            .compact()
            .with_writer(writer)
            .with_ansi(ansi)
            .with_env_filter(filter)
            .init();
    }
}

#[cfg(test)]
mod tests {
    use super::default_filter;
    use tracing_subscriber::EnvFilter;

    // The whole of the `hiroz_console` target fix is one string literal, and it is exactly
    // the kind of line a later edit drops without noticing.
    #[test]
    fn defaults_name_the_hu_target_and_parse() {
        for debug in [false, true] {
            let directives = default_filter(debug);
            assert!(
                directives.contains("hiroz_console="),
                "default filter for debug={debug} does not name the `hiroz_console` target: {directives}"
            );
            EnvFilter::try_new(directives)
                .unwrap_or_else(|e| panic!("default filter {directives:?} does not parse: {e}"));
        }
    }
}

//! CLI progress bars: tracing spans rendered as indicatif bars.
//!
//! Every long-running task (catalog extraction, description writing, table
//! data streaming, SQL sidecar emission, restore data loading) opens a
//! tracing span; [`init`] wires an [`IndicatifLayer`] into the subscriber so
//! each span becomes a terminal progress bar. Progress is updated at the
//! task sites with the `pb_*` span extensions.
//!
//! The layer is only installed for CLI commands, and only on a real TTY:
//! the TUI draws its own interface, and piped/cron runs must not emit
//! terminal-control noise. Without a subscriber every span call here is a
//! no-op, so instrumented code stays TUI- and test-safe.

use std::io::IsTerminal;

use indicatif::ProgressStyle;
use tracing_indicatif::IndicatifLayer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Install the CLI tracing subscriber with progress bars. Call once from
/// `dispatch` for non-TUI commands. Idempotent enough: `init` panics on a
/// double install, which the single call site never does.
pub fn init() {
    // No real terminal: keep output script-friendly (plain lines only).
    if !std::io::stderr().is_terminal() {
        return;
    }
    let layer = IndicatifLayer::new();
    // Progress-bar updates must not flood the log: `RUST_LOG` (default
    // `info`) controls both the bars' spans and any future log lines. The
    // `get_stderr_writer` writer interleaves log lines above the bars
    // instead of clobbering them.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .without_time()
                .with_writer(layer.get_stderr_writer()),
        )
        .with(layer)
        .init();
}

/// Style for tasks streaming a row count with no known total: spinner plus
/// elapsed time, name, and rows-so-far counter.
pub fn rows_style() -> ProgressStyle {
    ProgressStyle::with_template("{spinner} {elapsed:>3} {msg} {pos} rows")
        .expect("static template")
        .progress_chars("=>-")
}

/// Style for tasks with a known total: bar plus `pos/len` counter.
pub fn counted_style() -> ProgressStyle {
    ProgressStyle::with_template("{bar:30} {pos}/{len} {msg} ({eta})")
        .expect("static template")
        .progress_chars("=>-")
}

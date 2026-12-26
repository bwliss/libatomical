//! Log sinks: stderr (colourised on a TTY), null, and in-memory.

use super::time::timestamp_now;
use super::{format_line, Level};
use std::sync::Mutex;

/// A destination for formatted log lines.
pub trait LogSink: Send + Sync {
    /// Writes one log message at `level`.
    fn write(&self, level: Level, message: &str);
}

/// Sink to stderr with aquaFX TTY colourising.
pub struct StderrSink;

fn ansi_code(level: Level) -> &'static str {
    match level {
        Level::Diag => "90",
        Level::Prod => "32",
        Level::WarnI => "33",
        Level::WarnII => "38;5;208",
        Level::Error => "31",
        Level::Fatal => "1;91",
    }
}

fn color_enabled() -> bool {
    use std::io::IsTerminal;
    std::env::var_os("NO_COLOR").is_none() && std::io::stderr().is_terminal()
}

impl LogSink for StderrSink {
    fn write(&self, level: Level, message: &str) {
        if color_enabled() {
            let stamp = timestamp_now();
            let code = ansi_code(level);
            eprintln!("\u{1b}[2m{stamp}\u{1b}[0m \u{1b}[{code}m{level}\u{1b}[0m - {message}");
        } else {
            eprintln!("{}", format_line(level, message));
        }
    }
}

/// Sink that discards every log line.
pub struct NullSink;

impl LogSink for NullSink {
    fn write(&self, _level: Level, _message: &str) {}
}

/// Sink retaining formatted plain lines in memory for tests and inspectors.
#[derive(Default)]
pub struct MemorySink {
    lines: Mutex<Vec<String>>,
}

impl MemorySink {
    /// Creates an empty memory sink.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a snapshot of lines written so far.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl LogSink for MemorySink {
    fn write(&self, level: Level, message: &str) {
        self.lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format_line(level, message));
    }
}

//! Leveled logging
//!
//! Sinks are swappable, the level filter is global, and an optional process
//! session log mirrors every filtered line plain to disk.

pub mod session;
pub mod sink;
pub mod time;
#[cfg(feature = "tracing")]
pub mod tracing_bridge;

pub use session::{SessionLog, SESSION_LOG};
pub use sink::{LogSink, MemorySink, NullSink, StderrSink};

use std::sync::{OnceLock, RwLock};
use time::timestamp_now;

/// Log levels, ordered quiet to loud.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Pure diagnostics, off by default.
    Diag,
    /// Normal production messages, versions, startup state.
    Prod,
    /// A warning that changes nothing.
    WarnI,
    /// A warning that may degrade functionality, for fallbacks.
    WarnII,
    /// An error.
    Error,
    /// Fatal: logs, then panics.
    Fatal,
}

impl Level {
    /// All levels in quiet-to-loud order.
    pub const ALL: [Self; 6] = [
        Self::Diag,
        Self::Prod,
        Self::WarnI,
        Self::WarnII,
        Self::Error,
        Self::Fatal,
    ];

    /// Numeric form (`Diag` is 0).
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::Diag => 0,
            Self::Prod => 1,
            Self::WarnI => 2,
            Self::WarnII => 3,
            Self::Error => 4,
            Self::Fatal => 5,
        }
    }

    /// Numeric form, `None` outside `0..6`.
    #[must_use]
    pub fn from_u32(value: u32) -> Option<Self> {
        Self::ALL.get(usize::try_from(value).ok()?).copied()
    }

    /// Parses by display name or variant name, case-insensitive.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "diag" | "dbug" | "debug" | "trace" => Some(Self::Diag),
            "prod" | "info" => Some(Self::Prod),
            "warni" | "warn" | "warning" => Some(Self::WarnI),
            "warnii" | "sorry!" | "sorry" | "sry!" => Some(Self::WarnII),
            "error" | "err!" => Some(Self::Error),
            "fatal" => Some(Self::Fatal),
            _ => None,
        }
    }
}

impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Diag => "dbug",
            Self::Prod => "info",
            Self::WarnI => "warn",
            Self::WarnII => "sry!",
            Self::Error => "err!",
            Self::Fatal => "fatal",
        };
        write!(f, "{text}")
    }
}

/// Formats one log line: `HH:MM:SS.mmm <level> - <message>`.
#[must_use]
pub fn format_line(level: Level, message: &str) -> String {
    format!("{} {level} - {message}", timestamp_now())
}

struct State {
    min_level: Level,
    sink: Box<dyn LogSink>,
}

fn default_sink() -> Box<dyn LogSink> {
    #[cfg(target_os = "android")]
    {
        Box::new(NullSink)
    }
    #[cfg(not(target_os = "android"))]
    {
        Box::new(StderrSink)
    }
}

fn env_min_level() -> Level {
    for var in [
        "BWLISS_LOG_LEVEL",
        "KIT_LOG_LEVEL",
        "ATOMICAL_LOG_LEVEL",
        "AQUA_LOG_LEVEL",
    ] {
        if let Ok(value) = std::env::var(var) {
            if let Some(level) = Level::from_name(&value) {
                return level;
            }
        }
    }
    if std::env::var_os("KIT_ZDEBUG").is_some() {
        return Level::Diag;
    }
    Level::Prod
}

fn state() -> &'static RwLock<State> {
    static STATE: OnceLock<RwLock<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        RwLock::new(State {
            min_level: env_min_level(),
            sink: default_sink(),
        })
    })
}

/// Current minimum log level.
#[must_use]
pub fn level() -> Level {
    state()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .min_level
}

/// Sets the global minimum log level.
pub fn set_level(level: Level) {
    state()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .min_level = level;
}

/// Installs a log sink, replacing the current one.
pub fn set_sink(sink: Box<dyn LogSink>) {
    state()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .sink = sink;
}

/// Emits one message if `level` passes the global filter.
pub fn write(level: Level, message: &str) {
    let state = state()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if level >= state.min_level {
        state.sink.write(level, message);
        SESSION_LOG.write_line(&format_line(level, message));
    }
}

/// Emits a diagnostic (`dbug`) message.
pub fn diag(message: &str) {
    write(Level::Diag, message);
}

/// Emits a normal production (`info`) message.
pub fn prod(message: &str) {
    write(Level::Prod, message);
}

/// Emits a non-degrading warning (`warn`) message.
pub fn warn_i(message: &str) {
    write(Level::WarnI, message);
}

/// Emits a fallback/degraded-functionality warning (`sry!`) message.
pub fn warn_ii(message: &str) {
    write(Level::WarnII, message);
}

/// Emits an error (`err!`) message.
pub fn error(message: &str) {
    write(Level::Error, message);
}

/// Emits a fatal (`fatal`) message, then panics.
///
/// # Panics
/// Always panics after logging.
pub fn fatal(message: &str) -> ! {
    write(Level::Fatal, message);
    panic!("{message}");
}

/// Shorthand for [`diag`] using `format!` syntax.
#[macro_export]
macro_rules! log_diag {
    ($($arg:tt)*) => {
        $crate::logging::diag(&format!($($arg)*))
    };
}

/// Shorthand for [`prod`] (`info`) using `format!` syntax.
#[macro_export]
macro_rules! log_prod {
    ($($arg:tt)*) => {
        $crate::logging::prod(&format!($($arg)*))
    };
}

/// Shorthand for [`warn_i`] (`warn`) using `format!` syntax.
#[macro_export]
macro_rules! log_warn_i {
    ($($arg:tt)*) => {
        $crate::logging::warn_i(&format!($($arg)*))
    };
}

/// Shorthand for [`warn_ii`] (`sry!`) using `format!` syntax.
#[macro_export]
macro_rules! log_warn_ii {
    ($($arg:tt)*) => {
        $crate::logging::warn_ii(&format!($($arg)*))
    };
}

/// Shorthand for [`error`] (`err!`) using `format!` syntax.
#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::logging::error(&format!($($arg)*))
    };
}

/// Shorthand for [`fatal`] (`fatal`) using `format!` syntax.
#[macro_export]
macro_rules! log_fatal {
    ($($arg:tt)*) => {
        $crate::logging::fatal(&format!($($arg)*))
    };
}

#[cfg(test)]
pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::{
        diag, error, format_line, prod, set_level, set_sink, warn_i, warn_ii, Level, LogSink,
        MemorySink, StderrSink, SESSION_LOG, TEST_LOCK,
    };

    #[test]
    fn levels_are_ordered_and_round_trip() {
        assert!(Level::Diag < Level::Prod);
        assert!(Level::Prod < Level::WarnI);
        assert!(Level::WarnI < Level::WarnII);
        assert!(Level::WarnII < Level::Error);
        assert!(Level::Error < Level::Fatal);
        for level in Level::ALL {
            assert_eq!(Level::from_u32(level.as_u32()), Some(level));
        }
        assert_eq!(Level::from_u32(6), None);
        assert_eq!(Level::Diag.to_string(), "dbug");
        assert_eq!(Level::Prod.to_string(), "info");
        assert_eq!(Level::WarnI.to_string(), "warn");
        assert_eq!(Level::WarnII.to_string(), "sry!");
        assert_eq!(Level::Error.to_string(), "err!");
        assert_eq!(Level::Fatal.to_string(), "fatal");
        assert_eq!(Level::from_name("warn"), Some(Level::WarnI));
        assert_eq!(Level::from_name("SORRY!"), Some(Level::WarnII));
        assert_eq!(Level::from_name("sry!"), Some(Level::WarnII));
        assert_eq!(Level::from_name("err!"), Some(Level::Error));
        assert_eq!(Level::from_name("error"), Some(Level::Error));
        assert_eq!(Level::from_name("diag"), Some(Level::Diag));
    }

    #[test]
    fn line_format_is_timestamp_level_message() {
        let line = format_line(Level::Prod, "hello");
        assert!(line.ends_with(" info - hello"), "{line}");
        let stamp = &line[..12];
        let bytes = stamp.as_bytes();
        assert_eq!(bytes[2], b':');
        assert_eq!(bytes[5], b':');
        assert_eq!(bytes[8], b'.');
        assert!(stamp
            .chars()
            .enumerate()
            .all(|(i, c)| c.is_ascii_digit() || matches!(i, 2 | 5 | 8)));
    }

    #[test]
    fn filter_drops_quiet_levels() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let lines = std::sync::Arc::new(MemorySink::new());
        set_sink(Box::new(MemorySinkShim(std::sync::Arc::clone(&lines))));
        set_level(Level::WarnII);
        diag("marker-diag-hidden");
        prod("marker-prod-hidden");
        warn_i("marker-warn1-hidden");
        warn_ii("marker-warn2-shown");
        error("marker-error-shown");
        let snapshot = lines.lines();
        assert!(!snapshot.iter().any(|l| l.contains("marker-diag-hidden")));
        assert!(!snapshot.iter().any(|l| l.contains("marker-prod-hidden")));
        assert!(!snapshot.iter().any(|l| l.contains("marker-warn1-hidden")));
        assert!(snapshot.iter().any(|l| l.contains("marker-warn2-shown")));
        assert!(snapshot.iter().any(|l| l.contains("marker-error-shown")));
        set_level(Level::Prod);
        set_sink(Box::new(StderrSink));
    }

    #[test]
    fn session_log_mirrors_lines_to_file() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = std::env::temp_dir().join(format!("atomical-session-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&path);
        set_level(Level::Prod);
        SESSION_LOG.open(&path).expect("open session log");
        assert!(SESSION_LOG.is_open());
        assert_eq!(SESSION_LOG.path(), Some(path.clone()));
        prod("marker-session-line");
        SESSION_LOG.close();
        assert!(!SESSION_LOG.is_open());
        let text = std::fs::read_to_string(&path).expect("read session log");
        assert!(text.contains("session log started pid="), "{text}");
        assert!(text.contains("marker-session-line"), "{text}");
        assert!(text.contains("session log closed"), "{text}");
        let _ = std::fs::remove_file(&path);
    }

    struct MemorySinkShim(std::sync::Arc<MemorySink>);

    impl LogSink for MemorySinkShim {
        fn write(&self, level: Level, message: &str) {
            self.0.write(level, message);
        }
    }
}

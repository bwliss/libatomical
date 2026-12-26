//! `tracing` subscriber layer routing events into aquaFX-formatted logging.

use std::fmt::Write as _;

use tracing::field::{Field, Visit};
use tracing::{Event, Level as TracingLevel, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, Registry};

use super::Level;

fn map_level(level: TracingLevel) -> Level {
    match level {
        TracingLevel::TRACE | TracingLevel::DEBUG => Level::Diag,
        TracingLevel::INFO => Level::Prod,
        TracingLevel::WARN => Level::WarnI,
        TracingLevel::ERROR => Level::Error,
    }
}

struct FieldCollector {
    message: String,
    fields: String,
}

impl FieldCollector {
    fn new() -> Self {
        Self {
            message: String::new(),
            fields: String::new(),
        }
    }

    fn push_kv(&mut self, name: &str, value: &str) {
        if !self.fields.is_empty() {
            self.fields.push(' ');
        }
        let _ = write!(self.fields, "{name}={value}");
    }
}

impl Visit for FieldCollector {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let formatted = format!("{value:?}");
            self.push_kv(field.name(), &formatted);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.push_kv(field.name(), value);
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.push_kv(field.name(), &value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.push_kv(field.name(), &value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.push_kv(field.name(), if value { "true" } else { "false" });
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.push_kv(field.name(), &value.to_string());
    }
}

/// `tracing_subscriber::Layer` that emits every event through
/// [`crate::logging::write`].
pub struct AquaTracingLayer;

impl<S: Subscriber> Layer<S> for AquaTracingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let level = map_level(*meta.level());
        let mut collector = FieldCollector::new();
        event.record(&mut collector);

        let target = meta.target();
        let prefix = target.split("::").next().unwrap_or(target);
        let mut line = String::new();
        if !prefix.is_empty() {
            line.push_str(prefix);
            line.push_str(": ");
        }
        if !collector.message.is_empty() {
            line.push_str(&collector.message);
        }
        if !collector.fields.is_empty() {
            if !collector.message.is_empty() {
                line.push(' ');
            }
            line.push_str(&collector.fields);
        }
        super::write(level, &line);
    }
}

/// Installs the global `tracing` subscriber using [`AquaTracingLayer`] and an
/// `EnvFilter` seeded from `RUST_LOG` or `default_filter`.
///
/// Lowers [`crate::logging::set_level`] to [`Level::Diag`] when the filter
/// allows debug/trace output so `EnvFilter` remains the single authority.
pub fn init_tracing(default_filter: &str) {
    let filter_spec = std::env::var("RUST_LOG").unwrap_or_else(|_| default_filter.to_owned());
    let lower = filter_spec.to_ascii_lowercase();
    if lower.contains("debug") || lower.contains("trace") {
        super::set_level(Level::Diag);
    }
    let env_filter = EnvFilter::new(filter_spec);
    let _ = Registry::default()
        .with(env_filter)
        .with(AquaTracingLayer)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::{set_level, set_sink, LogSink, MemorySink, StderrSink};
    use std::sync::Arc;

    struct Shim(Arc<MemorySink>);
    impl LogSink for Shim {
        fn write(&self, level: Level, message: &str) {
            self.0.write(level, message);
        }
    }

    #[test]
    fn tracing_events_emit_in_aquafx_format() {
        let _guard = crate::logging::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mem = Arc::new(MemorySink::new());
        set_sink(Box::new(Shim(Arc::clone(&mem))));
        set_level(Level::Diag);
        let sub = Registry::default().with(AquaTracingLayer);
        tracing::subscriber::with_default(sub, || {
            tracing::info!(socket = "wayland-1", "kitwm is ready");
            tracing::warn!("fallback active");
            tracing::error!(code = 7, "boom");
        });
        let lines = mem.lines();
        assert!(lines
            .iter()
            .any(|l| l.contains(" info - ") && l.contains("kitwm is ready") && l.contains("socket=wayland-1")));
        assert!(lines
            .iter()
            .any(|l| l.contains(" warn - ") && l.contains("fallback active")));
        assert!(lines
            .iter()
            .any(|l| l.contains(" err! - ") && l.contains("boom") && l.contains("code=7")));
        set_level(Level::Prod);
        set_sink(Box::new(StderrSink));
    }
}

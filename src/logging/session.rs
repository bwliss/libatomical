//! The process session log file, mirroring every passing log line.

use super::{format_line, Level};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

struct SessionFile {
    path: PathBuf,
    file: std::fs::File,
}

/// Process-wide session log file; every line passing the filter is mirrored
/// plain to disk once opened.
pub struct SessionLog {
    state: Mutex<Option<SessionFile>>,
}

/// Global session log singleton.
pub static SESSION_LOG: SessionLog = SessionLog {
    state: Mutex::new(None),
};

impl SessionLog {
    /// Opens (creating or truncating) the session log file at `path`.
    /// Reopening replaces the current file.
    pub fn open(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&path)?;
        let mut slot = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(old) = slot.as_mut() {
            let _ = writeln!(
                old.file,
                "{}",
                format_line(Level::Prod, "session log closed (replaced)")
            );
        }
        *slot = Some(SessionFile {
            path: path.clone(),
            file,
        });
        if let Some(current) = slot.as_mut() {
            let _ = writeln!(
                current.file,
                "{}",
                format_line(
                    Level::Prod,
                    &format!(
                        "session log started pid={} path={}",
                        std::process::id(),
                        path.display()
                    )
                )
            );
        }
        Ok(())
    }

    /// Closes the session log file, if open.
    pub fn close(&self) {
        let mut slot = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(mut session) = slot.take() {
            let _ = writeln!(
                session.file,
                "{}",
                format_line(Level::Prod, "session log closed")
            );
        }
    }

    /// Whether a session log file is currently open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Path of the open session log file, if any.
    #[must_use]
    pub fn path(&self) -> Option<PathBuf> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|session| session.path.clone())
    }

    pub(super) fn write_line(&self, line: &str) {
        let mut slot = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = slot.as_mut() {
            if writeln!(session.file, "{line}").is_err() {
                *slot = None;
            }
        }
    }
}

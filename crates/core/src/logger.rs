use once_cell::sync::Lazy;
use std::fs::File;
use std::io::{self, LineWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tracing_subscriber::{fmt, EnvFilter};

static ACTIVE_LOG_FILE: Lazy<Arc<Mutex<Option<LineWriter<File>>>>> =
    Lazy::new(|| Arc::new(Mutex::new(None)));

static ANONYMOUS_LOGGING: AtomicBool = AtomicBool::new(false);

/// Enables or disables filename and path redaction in restoration logs.
pub fn set_anonymous_logging(enabled: bool) {
    ANONYMOUS_LOGGING.store(enabled, Ordering::Relaxed);
}

/// Returns true if filename and path redaction is currently enabled.
pub fn is_anonymous_logging() -> bool {
    ANONYMOUS_LOGGING.load(Ordering::Relaxed)
}

/// Formats a filename for logging, redacting it when anonymous logging is enabled.
pub fn format_log_name(name: &str) -> String {
    if !is_anonymous_logging() {
        return name.to_string();
    }
    match Path::new(name).extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => format!("[REDACTED].{}", ext),
        _ => "[REDACTED]".to_string(),
    }
}

/// Formats a filesystem path for logging, redacting it when anonymous logging is enabled.
pub fn format_log_path(path: &Path) -> String {
    if !is_anonymous_logging() {
        return path.display().to_string();
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => format!("[REDACTED].{}", ext),
        _ => "[REDACTED]".to_string(),
    }
}

/// A dual-destination writer that streams tracing events simultaneously to standard output
/// and to an active restoration log file with immediate per-line flushing.
#[derive(Clone, Copy, Debug, Default)]
pub struct DualWriter;

impl io::Write for DualWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stdout().write(buf);
        if let Ok(mut guard) = ACTIVE_LOG_FILE.lock() {
            if let Some(ref mut writer) = *guard {
                let _ = writer.write(buf);
                let _ = writer.flush();
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stdout().flush();
        if let Ok(mut guard) = ACTIVE_LOG_FILE.lock() {
            if let Some(ref mut writer) = *guard {
                let _ = writer.flush();
            }
        }
        Ok(())
    }
}

/// Initializes global tracing telemetry. Supports safe re-initialization in test fixtures.
pub fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(|| DualWriter)
        .try_init();
}

/// Sets the active destination file for runtime restoration logs.
pub fn set_active_log_file<P: AsRef<Path>>(path: P) -> io::Result<()> {
    if let Some(parent) = path.as_ref().parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    if let Ok(mut guard) = ACTIVE_LOG_FILE.lock() {
        *guard = Some(LineWriter::new(file));
    }
    Ok(())
}

/// Writes a timestamped structured milestone or error directly to the active log file and stdout.
pub fn log_restoration_event(message: &str) {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("[{}] {}\n", now, message);
    let _ = io::stdout().write(line.as_bytes());
    if let Ok(mut guard) = ACTIVE_LOG_FILE.lock() {
        if let Some(ref mut writer) = *guard {
            let _ = writer.write_all(line.as_bytes());
            let _ = writer.flush();
        }
    }
}

/// Flushes pending bytes in the active restoration log file buffer to disk.
pub fn flush_active_log_file() {
    if let Ok(mut guard) = ACTIVE_LOG_FILE.lock() {
        if let Some(ref mut writer) = *guard {
            let _ = writer.flush();
        }
    }
}

/// Flushes and closes the active restoration log file.
pub fn close_active_log_file() {
    if let Ok(mut guard) = ACTIVE_LOG_FILE.lock() {
        if let Some(mut writer) = guard.take() {
            let _ = writer.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_anonymous_logging_redacts_names_and_paths() {
        set_anonymous_logging(false);
        assert_eq!(format_log_name("vacation.jpg"), "vacation.jpg");

        set_anonymous_logging(true);
        assert_eq!(format_log_name("vacation.jpg"), "[REDACTED].jpg");
        assert_eq!(
            format_log_path(Path::new("/secret/album/vacation.jpg")),
            "[REDACTED].jpg"
        );
        assert_eq!(format_log_name("noext"), "[REDACTED]");
        set_anonymous_logging(false);
    }
}

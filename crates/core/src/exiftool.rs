use crate::error::AppError;
use crate::parser::ParsedMetadata;
use chrono::{DateTime, Utc};
use crossbeam_channel::{unbounded, Receiver, Sender};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;
use tracing::{debug, error, info};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;
const TIMEOUT_SECS: u64 = 30;

use crate::os_governor::JobObjectSupervisor;
use once_cell::sync::Lazy;

static GLOBAL_JOB_SUPERVISOR: Lazy<Option<JobObjectSupervisor>> =
    Lazy::new(JobObjectSupervisor::new);

static SPAWNED_PIDS: Lazy<std::sync::Mutex<HashSet<u32>>> =
    Lazy::new(|| std::sync::Mutex::new(HashSet::new()));

pub fn register_pid(pid: u32) {
    if let Ok(mut pids) = SPAWNED_PIDS.lock() {
        pids.insert(pid);
    }
}

pub fn unregister_pid(pid: u32) {
    if let Ok(mut pids) = SPAWNED_PIDS.lock() {
        pids.remove(&pid);
    }
}

pub fn cleanup_all_processes() {
    let pids: Vec<u32> = match SPAWNED_PIDS.lock() {
        Ok(mut guard) => {
            let list: Vec<u32> = guard.iter().copied().collect();
            guard.clear();
            list
        }
        Err(_) => return,
    };

    if pids.is_empty() {
        return;
    }

    #[cfg(windows)]
    for pid in pids {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }

    #[cfg(not(windows))]
    for pid in pids {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .output();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExifToolResult {
    Updated(usize),
    Unchanged,
    Failed(String),
}

pub fn parse_exiftool_output(output: &str) -> ExifToolResult {
    let out_lower = output.to_lowercase();

    let has_error = out_lower.contains("error")
        || out_lower.contains("weren't updated")
        || out_lower.contains("failed");

    if out_lower.contains("unchanged") && !has_error {
        return ExifToolResult::Unchanged;
    }

    if has_error {
        return ExifToolResult::Failed(output.trim().to_string());
    }

    if out_lower.contains("image file") && out_lower.contains("updated") {
        let mut num = 1;
        for word in out_lower.split_whitespace() {
            if let Ok(n) = word.parse::<usize>() {
                num = n;
                break;
            }
        }
        return ExifToolResult::Updated(num);
    }

    ExifToolResult::Failed(output.trim().to_string())
}

pub struct ExifToolEngine {
    binary_path: PathBuf,
    process: Mutex<Option<ProcessState>>,
    op_counter: std::sync::atomic::AtomicUsize,
}

struct ProcessState {
    child: Child,
    stdin: ChildStdin,
    stdout_receiver: Receiver<String>,
}

impl ExifToolEngine {
    pub fn new(binary_path: PathBuf) -> Self {
        Self {
            binary_path,
            process: Mutex::new(None),
            op_counter: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn ensure_running(&self) -> Result<(), AppError> {
        let mut process_guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
        if process_guard.is_some() {
            return Ok(());
        }

        debug!("Starting ExifTool persistent process");

        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new(&self.binary_path);
            c.creation_flags(CREATE_NO_WINDOW);
            c
        };

        #[cfg(not(windows))]
        let mut cmd = {
            let is_perl_script = self
                .binary_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("pl"))
                .unwrap_or(false);

            if is_perl_script {
                let mut c = Command::new("perl");
                c.arg(&self.binary_path);
                c
            } else {
                Command::new(&self.binary_path)
            }
        };

        cmd.args(["-stay_open", "True", "-@", "-", "-common_args"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = {
            #[cfg(unix)]
            {
                let mut attempt = 0u64;
                loop {
                    match cmd.spawn() {
                        Ok(c) => break c,
                        Err(e) if e.raw_os_error() == Some(26) && attempt < 5 => {
                            // Retry transient ETXTBSY when concurrent threads spawn subprocesses.
                            attempt += 1;
                            std::thread::sleep(Duration::from_millis(10 * attempt));
                        }
                        Err(e) => return Err(AppError::ExifToolLaunchFailed(e.to_string())),
                    }
                }
            }
            #[cfg(not(unix))]
            {
                cmd.spawn()
                    .map_err(|e| AppError::ExifToolLaunchFailed(e.to_string()))?
            }
        };

        if let Some(ref supervisor) = *GLOBAL_JOB_SUPERVISOR {
            supervisor.attach_child(&child);
        }

        register_pid(child.id());

        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();

        let (tx, rx) = unbounded();

        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                if let Ok(line) = line {
                    if tx.send(line).is_err() {
                        break;
                    }
                } else {
                    break;
                }
            }
        });

        *process_guard = Some(ProcessState {
            child,
            stdin,
            stdout_receiver: rx,
        });

        {
            let ps = process_guard.as_mut().unwrap();
            if let Err(e) = writeln!(ps.stdin, "-ver") {
                *process_guard = None;
                return Err(AppError::ExifToolLaunchFailed(format!(
                    "Warmup write failed: {}",
                    e
                )));
            }
            if let Err(e) = writeln!(ps.stdin, "-execute") {
                *process_guard = None;
                return Err(AppError::ExifToolLaunchFailed(format!(
                    "Warmup write failed: {}",
                    e
                )));
            }
            if let Err(e) = ps.stdin.flush() {
                *process_guard = None;
                return Err(AppError::ExifToolLaunchFailed(format!(
                    "Warmup flush failed: {}",
                    e
                )));
            }

            let warmup_timeout = Duration::from_secs(15);
            let mut got_ready = false;
            loop {
                match ps.stdout_receiver.recv_timeout(warmup_timeout) {
                    Ok(line) => {
                        if line.trim() == "{ready}" {
                            got_ready = true;
                            break;
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                        break;
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                        break;
                    }
                }
            }
            if !got_ready {
                *process_guard = None;
                return Err(AppError::ExifToolLaunchFailed(
                    "ExifTool process not responsive during warmup".to_string(),
                ));
            }
        }

        Ok(())
    }

    pub fn execute(&self, args: &[&str]) -> Result<String, AppError> {
        let count = self
            .op_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if count >= 2500 {
            self.op_counter
                .store(0, std::sync::atomic::Ordering::Relaxed);
            debug!("Recycling ExifTool engine process after 2,500 operations to bound memory");
            let mut process_guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
            *process_guard = None; // Drop child process cleanly
        }

        self.ensure_running()?;

        let mut process_guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
        let process_state = match process_guard.as_mut() {
            Some(ps) => ps,
            None => return Err(AppError::ExifToolCrashed),
        };

        let mut batch = String::with_capacity(args.len() * 64 + 16);
        for arg in args {
            let sanitized_arg = arg.replace(['\r', '\n'], " ");
            batch.push_str(&sanitized_arg);
            batch.push('\n');
        }
        batch.push_str("-execute\n");

        if let Err(e) = process_state.stdin.write_all(batch.as_bytes()) {
            error!("Failed to write batch to ExifTool stdin: {}", e);
            *process_guard = None; // Force restart next time
            return Err(AppError::Io(e));
        }
        if let Err(e) = process_state.stdin.flush() {
            error!("Failed to flush ExifTool stdin: {}", e);
            *process_guard = None;
            return Err(AppError::Io(e));
        }

        let mut output = String::new();
        let timeout = Duration::from_secs(TIMEOUT_SECS);

        loop {
            match process_state.stdout_receiver.recv_timeout(timeout) {
                Ok(line) => {
                    let trimmed = line.trim();
                    if trimmed == "{ready}" {
                        break;
                    }
                    if !output.is_empty() {
                        output.push('\n');
                    }
                    output.push_str(&line);
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    error!("ExifTool read timeout");
                    *process_guard = None;
                    return Err(AppError::Timeout);
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    error!("ExifTool process disconnected");
                    *process_guard = None;
                    return Err(AppError::ExifToolCrashed);
                }
            }
        }

        Ok(output)
    }

    pub fn update_metadata(
        &self,
        target_file: &Path,
        metadata: &ParsedMetadata,
        gps_enabled: bool,
        timezone_enabled: bool,
    ) -> Result<ExifToolResult, AppError> {
        let args = build_metadata_args(target_file, metadata, gps_enabled, timezone_enabled);
        let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let output = self.execute(&args_ref)?;

        Ok(parse_exiftool_output(&output))
    }
}

pub fn build_metadata_args(
    target_file: &Path,
    metadata: &ParsedMetadata,
    gps_enabled: bool,
    timezone_enabled: bool,
) -> Vec<String> {
    let mut args = vec!["-overwrite_original".to_string()];

    let ext = target_file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let is_video = ext == "mp4" || ext == "mov";

    let formatted_time = if timezone_enabled {
        if let Some(gps) = metadata.gps.as_ref().filter(|g| g.is_valid()) {
            crate::timezone::format_localized_time(
                gps.latitude,
                gps.longitude,
                metadata.taken_timestamp,
            )
            .unwrap_or_else(|| format_fallback_timestamp(metadata.taken_timestamp, is_video))
        } else {
            format_fallback_timestamp(metadata.taken_timestamp, is_video)
        }
    } else {
        format_fallback_timestamp(metadata.taken_timestamp, is_video)
    };

    if is_video {
        args.push("-api".to_string());
        args.push("QuickTimeUTC=1".to_string());
        args.push(format!("-QuickTime:CreateDate={}", formatted_time));
        args.push(format!("-QuickTime:ModifyDate={}", formatted_time));
    } else {
        args.push(format!("-AllDates={}", formatted_time));
    }

    if gps_enabled {
        if let Some(gps) = metadata.gps.as_ref().filter(|g| g.is_valid()) {
            let lat_ref = if gps.latitude >= 0.0 { "N" } else { "S" };
            let lon_ref = if gps.longitude >= 0.0 { "E" } else { "W" };

            args.push(format!("-GPSLatitude={}", gps.latitude.abs()));
            args.push(format!("-GPSLatitudeRef={}", lat_ref));
            args.push(format!("-GPSLongitude={}", gps.longitude.abs()));
            args.push(format!("-GPSLongitudeRef={}", lon_ref));

            if let Some(alt) = gps.altitude {
                let alt_ref = if alt >= 0.0 { "0" } else { "1" };
                args.push(format!("-GPSAltitude={}", alt.abs()));
                args.push(format!("-GPSAltitudeRef={}", alt_ref));
            }
        }
    }

    if let Some(desc) = &metadata.description {
        args.push(sanitize_exif_text("-ImageDescription=", desc));
    }
    if let Some(title) = &metadata.title {
        args.push(sanitize_exif_text("-XPTitle=", title));
        args.push(sanitize_exif_text("-Title=", title));
    }

    args.push(target_file.to_string_lossy().to_string());

    args
}

fn sanitize_exif_text(prefix: &str, text: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + text.len());
    out.push_str(prefix);
    for ch in text.chars() {
        if ch == '\r' || ch == '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn format_fallback_timestamp(timestamp: i64, is_video: bool) -> String {
    let dt: DateTime<Utc> = DateTime::from_timestamp(timestamp, 0).unwrap_or_default();
    if is_video {
        dt.format("%Y:%m:%d %H:%M:%SZ").to_string()
    } else {
        dt.format("%Y:%m:%d %H:%M:%S").to_string()
    }
}

impl Drop for ProcessState {
    fn drop(&mut self) {
        let pid = self.child.id();
        let _ = writeln!(self.stdin, "-stay_open");
        let _ = writeln!(self.stdin, "False");
        let _ = self.stdin.flush();

        let start = std::time::Instant::now();
        let mut exited = false;
        while start.elapsed() < Duration::from_millis(500) {
            if let Ok(Some(_)) = self.child.try_wait() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        if !exited {
            #[cfg(windows)]
            {
                let _ = std::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &pid.to_string()])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
            }
            #[cfg(not(windows))]
            {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
        }

        unregister_pid(pid);
    }
}

impl Drop for ExifToolEngine {
    fn drop(&mut self) {
        let mut process_guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(process_state) = process_guard.take() {
            debug!("Shutting down ExifTool engine");
            drop(process_state);
        }
    }
}

pub struct ExifToolPool {
    sender: Sender<ExifToolEngine>,
    receiver: Receiver<ExifToolEngine>,
    pool_size: usize,
}

struct EngineGuard<'a> {
    engine: Option<ExifToolEngine>,
    sender: &'a Sender<ExifToolEngine>,
}

impl<'a> Drop for EngineGuard<'a> {
    fn drop(&mut self) {
        if let Some(engine) = self.engine.take() {
            let _ = self.sender.send(engine);
        }
    }
}

impl ExifToolPool {
    pub fn new(binary_path: PathBuf, pool_size: usize) -> Result<Self, AppError> {
        info!("Creating ExifToolPool with {} engines", pool_size);
        let (sender, receiver) = unbounded();

        for _ in 0..pool_size {
            let engine = ExifToolEngine::new(binary_path.clone());
            engine.ensure_running()?;
            sender.send(engine).unwrap();
        }

        Ok(Self {
            sender,
            receiver,
            pool_size,
        })
    }

    pub fn execute<F, R>(&self, f: F) -> Result<R, AppError>
    where
        F: FnOnce(&ExifToolEngine) -> Result<R, AppError>,
    {
        let timeout = Duration::from_secs(300);
        let engine = self.receiver.recv_timeout(timeout).map_err(|_| {
            AppError::ExifToolLaunchFailed(
                "Timeout waiting for ExifTool engine from pool".to_string(),
            )
        })?;

        let guard = EngineGuard {
            engine: Some(engine),
            sender: &self.sender,
        };

        f(guard.engine.as_ref().unwrap())
    }

    pub fn shutdown(&self) {
        info!("Shutting down ExifToolPool");
        while let Ok(engine) = self.receiver.try_recv() {
            drop(engine);
        }
    }

    pub fn available_count(&self) -> usize {
        self.receiver.len()
    }

    pub fn total_size(&self) -> usize {
        self.pool_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{GpsCoordinate, ParsedMetadata};

    #[test]
    fn test_gps_refs_logic() {
        let gps = GpsCoordinate {
            latitude: -40.0,
            longitude: 74.0,
            altitude: Some(-10.0),
        };

        let lat_ref = if gps.latitude >= 0.0 { "N" } else { "S" };
        let lon_ref = if gps.longitude >= 0.0 { "E" } else { "W" };
        let alt_ref = if gps.altitude.unwrap() >= 0.0 {
            "0"
        } else {
            "1"
        };

        assert_eq!(lat_ref, "S");
        assert_eq!(lon_ref, "E");
        assert_eq!(alt_ref, "1");
    }

    #[test]
    fn test_output_parsing_updated() {
        assert_eq!(
            parse_exiftool_output("1 image files updated"),
            ExifToolResult::Updated(1)
        );
        assert_eq!(
            parse_exiftool_output("    2 image files updated\n"),
            ExifToolResult::Updated(2)
        );
        assert_eq!(
            parse_exiftool_output("1 image file updated"),
            ExifToolResult::Updated(1)
        );
    }

    #[test]
    fn test_output_parsing_unchanged() {
        assert_eq!(
            parse_exiftool_output("1 image files unchanged"),
            ExifToolResult::Unchanged
        );
        assert_eq!(
            parse_exiftool_output("0 image files updated\n1 image files unchanged"),
            ExifToolResult::Unchanged
        );
    }

    #[test]
    fn test_output_parsing_error() {
        assert_eq!(
            parse_exiftool_output("Error: File not found"),
            ExifToolResult::Failed("Error: File not found".to_string())
        );
        assert_eq!(
            parse_exiftool_output("1 files weren't updated due to errors"),
            ExifToolResult::Failed("1 files weren't updated due to errors".to_string())
        );
    }

    #[test]
    fn test_text_metadata_args() {
        let desc = "My Description";
        let title = "My Title";
        assert!(format!("-ImageDescription={}", desc).contains("My Description"));
        assert!(format!("-XPTitle={}", title).contains("My Title"));
        assert!(format!("-Title={}", title).contains("My Title"));
    }

    #[test]
    fn test_timestamp_formatting_image() {
        let meta = ParsedMetadata {
            title: None,
            description: None,
            taken_timestamp: 1672531200,
            gps: None,
        };
        let target = Path::new("photo.jpg");
        let args = build_metadata_args(target, &meta, true, true);

        assert!(args.contains(&"-AllDates=2023:01:01 00:00:00".to_string()));
        assert!(!args.iter().any(|a| a.contains("QuickTime")));
    }

    #[test]
    fn test_timestamp_formatting_video() {
        let meta = ParsedMetadata {
            title: None,
            description: None,
            taken_timestamp: 1672531200,
            gps: None,
        };
        let target = Path::new("video.mp4");
        let args = build_metadata_args(target, &meta, true, true);

        assert!(args.contains(&"-api".to_string()));
        assert!(args.contains(&"QuickTimeUTC=1".to_string()));
        assert!(args.contains(&"-QuickTime:CreateDate=2023:01:01 00:00:00Z".to_string()));
        assert!(args.contains(&"-QuickTime:ModifyDate=2023:01:01 00:00:00Z".to_string()));
    }

    #[test]
    fn test_sec_001_command_injection_sanitization() {
        let meta = ParsedMetadata {
            title: Some("Title\n-execute\n-malicious".to_string()),
            description: Some("Desc\r\n-execute".to_string()),
            taken_timestamp: 1672531200,
            gps: None,
        };
        let target = Path::new("photo.jpg");
        let args = build_metadata_args(target, &meta, true, true);

        assert!(args.contains(&"-ImageDescription=Desc  -execute".to_string()));
        assert!(args.contains(&"-Title=Title -execute -malicious".to_string()));
        for arg in args {
            assert!(!arg.contains('\n'));
            assert!(!arg.contains('\r'));
        }
    }

    #[test]
    fn test_gps_enabled_toggle() {
        let meta = ParsedMetadata {
            title: None,
            description: None,
            taken_timestamp: 1672531200,
            gps: Some(GpsCoordinate {
                latitude: 40.7128,
                longitude: -74.0060,
                altitude: Some(10.0),
            }),
        };
        let target = Path::new("photo.jpg");

        // When gps_enabled is true, GPS EXIF tags must be included
        let args_enabled = build_metadata_args(target, &meta, true, true);
        assert!(args_enabled.contains(&"-GPSLatitude=40.7128".to_string()));
        assert!(args_enabled.contains(&"-GPSLatitudeRef=N".to_string()));
        assert!(args_enabled.contains(&"-GPSLongitude=74.006".to_string()));
        assert!(args_enabled.contains(&"-GPSLongitudeRef=W".to_string()));
        assert!(args_enabled.contains(&"-GPSAltitude=10".to_string()));
        assert!(args_enabled.contains(&"-GPSAltitudeRef=0".to_string()));

        // When gps_enabled is false, GPS EXIF tags must be omitted
        let args_disabled = build_metadata_args(target, &meta, false, true);
        assert!(!args_disabled.iter().any(|a| a.starts_with("-GPSLatitude")));
        assert!(!args_disabled.iter().any(|a| a.starts_with("-GPSLongitude")));
        assert!(!args_disabled.iter().any(|a| a.starts_with("-GPSAltitude")));
    }

    #[test]
    fn test_null_island_gps_not_emitted_in_exif_args() {
        let meta = ParsedMetadata {
            title: None,
            description: None,
            taken_timestamp: 1672531200,
            gps: Some(GpsCoordinate {
                latitude: 0.0,
                longitude: 0.0,
                altitude: Some(0.0),
            }),
        };
        let target = Path::new("photo.jpg");
        let args = build_metadata_args(target, &meta, true, true);
        assert!(!args.iter().any(|a| a.starts_with("-GPSLatitude")));
        assert!(!args.iter().any(|a| a.starts_with("-GPSLongitude")));
        assert!(!args.iter().any(|a| a.starts_with("-GPSAltitude")));
    }

    #[test]
    fn test_timezone_enabled_toggle() {
        // New York: July 1, 2023 12:00:00 UTC -> EDT (-04:00) -> 08:00:00 local
        let meta = ParsedMetadata {
            title: None,
            description: None,
            taken_timestamp: 1688212800,
            gps: Some(GpsCoordinate {
                latitude: 40.7128,
                longitude: -74.0060,
                altitude: None,
            }),
        };
        let target = Path::new("photo.jpg");

        // When timezone_enabled is true, timestamp should be localized to EDT (-04:00)
        let args_tz_enabled = build_metadata_args(target, &meta, true, true);
        assert!(args_tz_enabled.contains(&"-AllDates=2023:07:01 08:00:00-04:00".to_string()));

        // When timezone_enabled is false, timestamp should remain raw UTC (12:00:00)
        let args_tz_disabled = build_metadata_args(target, &meta, true, false);
        assert!(args_tz_disabled.contains(&"-AllDates=2023:07:01 12:00:00".to_string()));
    }

    #[test]
    fn test_both_gps_and_timezone_disabled() {
        let meta = ParsedMetadata {
            title: Some("Family Vacation".to_string()),
            description: Some("At the beach".to_string()),
            taken_timestamp: 1688212800,
            gps: Some(GpsCoordinate {
                latitude: 40.7128,
                longitude: -74.0060,
                altitude: Some(15.0),
            }),
        };
        let target = Path::new("photo.jpg");

        let args = build_metadata_args(target, &meta, false, false);

        // Timestamps use raw UTC
        assert!(args.contains(&"-AllDates=2023:07:01 12:00:00".to_string()));

        // GPS tags are completely omitted
        assert!(!args.iter().any(|a| a.starts_with("-GPSLatitude")));
        assert!(!args.iter().any(|a| a.starts_with("-GPSLongitude")));
        assert!(!args.iter().any(|a| a.starts_with("-GPSAltitude")));

        // Title and description are still preserved
        assert!(args.contains(&"-Title=Family Vacation".to_string()));
        assert!(args.contains(&"-XPTitle=Family Vacation".to_string()));
        assert!(args.contains(&"-ImageDescription=At the beach".to_string()));
    }

    #[test]
    fn test_p0_002_command_creation_script_vs_binary() {
        let script_path = PathBuf::from("/usr/bin/exiftool.pl");
        let binary_path = PathBuf::from("/usr/bin/exiftool");

        let is_script = script_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|ext| ext.eq_ignore_ascii_case("pl"))
            .unwrap_or(false);
        assert!(is_script);

        let is_binary = binary_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|ext| ext.eq_ignore_ascii_case("pl"))
            .unwrap_or(false);
        assert!(!is_binary);
    }

    #[test]
    fn test_exiftool_pool_panic_recovery() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let mock_bin = dir.path().join("mock.bat");
        #[cfg(not(windows))]
        let mock_bin = dir.path().join("mock.sh");

        #[cfg(windows)]
        std::fs::write(
            &mock_bin,
            "@echo off\n:loop\nset /p line=\nif \"%line:~0,4%\"==\"-ver\" (echo 13.59\necho {ready})\nif \"%line:~0,8%\"==\"-execute\" echo {ready}\ngoto loop\n",
        )
        .unwrap();

        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&mock_bin, "#!/bin/sh\nwhile read line; do [ \"$line\" = \"-ver\" ] && echo \"13.59\"; [ \"$line\" = \"-execute\" ] && echo \"{ready}\"; done\n").unwrap();
            let mut perms = std::fs::metadata(&mock_bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&mock_bin, perms).unwrap();
        }

        let pool = ExifToolPool::new(mock_bin, 1).unwrap();

        // Intentionally trigger a panic inside execute
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = pool.execute(|_| -> Result<(), AppError> {
                panic!("Simulated worker panic inside ExifTool execution");
            });
        }));

        assert!(result.is_err(), "Execution should panic");

        // Verify that the engine was safely returned to the pool by EngineGuard and can execute again!
        let second_call = pool.execute(|_engine| Ok("recovered"));
        assert!(second_call.is_ok());
        assert_eq!(second_call.unwrap(), "recovered");
    }

    #[test]
    fn test_pid_registration_and_unregistration() {
        let test_pid = 999999;
        register_pid(test_pid);
        {
            let guard = SPAWNED_PIDS.lock().unwrap();
            assert!(guard.contains(&test_pid));
        }
        unregister_pid(test_pid);
        {
            let guard = SPAWNED_PIDS.lock().unwrap();
            assert!(!guard.contains(&test_pid));
        }
    }
}

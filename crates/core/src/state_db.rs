use crate::error::AppError;
use rusqlite::{
    params,
    types::{FromSql, FromSqlResult, ToSqlOutput, ValueRef},
    Connection, ToSql,
};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::SystemTime;
use tracing::warn;

pub type FileId = i64;
pub type JsonId = i64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FilePath {
    Real {
        base_components: usize,
        abs: PathBuf,
    },
    Zip {
        archive: PathBuf,
        internal: String,
    },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RecentRun {
    pub id: String,
    pub title: String,
    pub last_active: String,
    pub percent_complete: u32,
    pub completed_files: usize,
    pub total_files: usize,
    pub has_recovery_data: bool,
}

impl FilePath {
    pub fn zip(archive: PathBuf, internal: String) -> Result<Self, AppError> {
        if internal.contains("..") || internal.starts_with('/') || internal.starts_with('\\') {
            return Err(AppError::InvalidFilePath(format!(
                "Invalid path in zip: {}",
                internal
            )));
        }
        Ok(Self::Zip { archive, internal })
    }

    pub fn to_storage_string(&self) -> String {
        match self {
            Self::Real {
                base_components,
                abs,
            } => format!("R:{}|{}", base_components, abs.to_string_lossy()),
            Self::Zip { archive, internal } => {
                format!("Z:{}|{}", archive.to_string_lossy(), internal)
            }
        }
    }

    pub fn folder(&self) -> String {
        match self {
            Self::Real { abs, .. } => abs
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .to_string_lossy()
                .to_string(),
            Self::Zip { archive, internal } => {
                let internal_path = Path::new(internal);
                let folder = internal_path
                    .parent()
                    .unwrap_or_else(|| Path::new(""))
                    .to_string_lossy()
                    .to_string();
                format!("{}|{}", archive.to_string_lossy(), folder)
            }
        }
    }
}

impl ToSql for FilePath {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.to_storage_string()))
    }
}

impl FromSql for FilePath {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let s = value.as_str()?;
        if let Some(real_path) = s.strip_prefix("R:") {
            if let Some((base, path)) = real_path.split_once('|') {
                if !base.is_empty() && base.chars().all(|c| c.is_ascii_digit()) {
                    use std::str::FromStr;
                    return Ok(Self::Real {
                        base_components: usize::from_str(base).unwrap_or(0),
                        abs: PathBuf::from(path),
                    });
                }
            }
            Ok(Self::Real {
                base_components: 0,
                abs: PathBuf::from(real_path),
            })
        } else if let Some(zip_path) = s.strip_prefix("Z:") {
            let parts: Vec<&str> = zip_path.splitn(2, '|').collect();
            if parts.len() == 2 {
                Ok(Self::Zip {
                    archive: PathBuf::from(parts[0]),
                    internal: parts[1].to_string(),
                })
            } else {
                Err(rusqlite::types::FromSqlError::InvalidType)
            }
        } else {
            Err(rusqlite::types::FromSqlError::InvalidType)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(u8)]
pub enum FileStatus {
    Pending = 0,
    Matched = 1,
    MatchedLowConfidence = 2,
    Unmatched = 3,
    Processing = 4,
    Completed = 5,
    Error = 6,
    Skipped = 7,
}

impl FileStatus {
    pub fn can_claim(self) -> bool {
        matches!(
            self,
            Self::Matched | Self::MatchedLowConfidence | Self::Unmatched
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Error | Self::Skipped)
    }
}

impl ToSql for FileStatus {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(*self as u8))
    }
}

impl FromSql for FileStatus {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let v = value.as_i64()?;
        match v {
            0 => Ok(Self::Pending),
            1 => Ok(Self::Matched),
            2 => Ok(Self::MatchedLowConfidence),
            3 => Ok(Self::Unmatched),
            4 => Ok(Self::Processing),
            5 => Ok(Self::Completed),
            6 => Ok(Self::Error),
            7 => Ok(Self::Skipped),
            _ => Err(rusqlite::types::FromSqlError::InvalidType),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaFile {
    pub id: FileId,
    pub path: FilePath,
    pub filename: String,
    pub extension: String,
    pub size: i64,
    pub status: FileStatus,
    pub json_path: Option<FilePath>,
    pub match_confidence: Option<u8>,
    pub match_tier: Option<u8>,
    pub error_message: Option<String>,
    pub has_live_video: bool,
}

#[derive(Debug, Clone)]
pub struct MediaFileInsert {
    pub path: FilePath,
    pub filename: String,
    pub extension: String,
    pub size: i64,
}

#[derive(Debug, Clone)]
pub struct JsonEntry {
    pub id: JsonId,
    pub path: FilePath,
    pub filename: String,
}

#[derive(Debug, Clone)]
pub struct MatchResult {
    pub id: FileId,
    pub json_path: Option<FilePath>,
    pub match_confidence: Option<u8>,
    pub match_tier: Option<u8>,
    pub status: FileStatus,
    pub has_live_video: bool,
}

pub enum StatusUpdate {
    Completed(FileId),
    Error(FileId, String),
    Skipped(FileId, String),
    Flush(SyncSender<Result<(), String>>),
    Terminate,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct RecoverableUpdate {
    pub id: FileId,
    pub status: FileStatus,
    pub error_message: Option<String>,
}

pub struct StateDatabase {
    pub conn: Arc<Mutex<Connection>>,
    writer_tx: SyncSender<StatusUpdate>,
    writer_handle: Option<JoinHandle<()>>,
    is_broken: Arc<std::sync::atomic::AtomicBool>,
    db_dir: PathBuf,
}

impl StateDatabase {
    pub fn save_execution_contract(
        &self,
        config: &crate::config::Config,
        destination: &Path,
    ) -> Result<(), AppError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let dest_str = destination.to_string_lossy().to_string();

        let extensions = serde_json::json!({
            "images": config.supported_image_extensions,
            "videos": config.supported_video_extensions
        })
        .to_string();

        let live_photo = serde_json::to_string(&config.live_photo_pairs).unwrap_or_default();
        let processing = serde_json::json!({
            "gps_enabled": config.processing.gps_enabled,
            "timezone_enabled": config.processing.timezone_enabled,
            "unmatched_enabled": config.processing.unmatched_enabled,
            "output_mode": config.processing.output_mode,
        })
        .to_string();

        let matching = serde_json::to_string(&config.matching).unwrap_or_default();

        let tx = conn.transaction()?;

        tx.execute(
            "INSERT OR REPLACE INTO run_config (key, value) VALUES (?1, ?2)",
            rusqlite::params!["destination", dest_str],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO run_config (key, value) VALUES (?1, ?2)",
            rusqlite::params!["contract_extensions", extensions],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO run_config (key, value) VALUES (?1, ?2)",
            rusqlite::params!["contract_live_photo", live_photo],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO run_config (key, value) VALUES (?1, ?2)",
            rusqlite::params!["contract_processing", processing],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO run_config (key, value) VALUES (?1, ?2)",
            rusqlite::params!["contract_matching", matching],
        )?;

        tx.commit()?;
        Ok(())
    }

    pub fn load_execution_contract(
        &self,
        config: &mut crate::config::Config,
    ) -> Result<Option<PathBuf>, AppError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());

        let get_val = |key: &str| -> Option<String> {
            conn.query_row(
                "SELECT value FROM run_config WHERE key = ?1",
                rusqlite::params![key],
                |row| row.get(0),
            )
            .ok()
        };

        let dest = get_val("destination").map(PathBuf::from);

        if let Some(ext) = get_val("contract_extensions") {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&ext) {
                if let Some(images) = val.get("images").and_then(|v| v.as_array()) {
                    config.supported_image_extensions = images
                        .iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect();
                }
                if let Some(videos) = val.get("videos").and_then(|v| v.as_array()) {
                    config.supported_video_extensions = videos
                        .iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect();
                }
            }
        }

        if let Some(lp) = get_val("contract_live_photo") {
            if let Ok(lp_cfg) = serde_json::from_str(&lp) {
                config.live_photo_pairs = lp_cfg;
            }
        }

        if let Some(proc) = get_val("contract_processing") {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&proc) {
                if let Some(gps) = val.get("gps_enabled").and_then(|v| v.as_bool()) {
                    config.processing.gps_enabled = gps;
                }
                if let Some(tz) = val.get("timezone_enabled").and_then(|v| v.as_bool()) {
                    config.processing.timezone_enabled = tz;
                }
                if let Some(unmatched) = val.get("unmatched_enabled").and_then(|v| v.as_bool()) {
                    config.processing.unmatched_enabled = unmatched;
                }
                if let Some(out_mode) = val.get("output_mode") {
                    if let Ok(mode) = serde_json::from_value(out_mode.clone()) {
                        config.processing.output_mode = mode;
                    }
                }
            }
        }

        if let Some(match_cfg) = get_val("contract_matching") {
            if let Ok(mc) = serde_json::from_str(&match_cfg) {
                config.matching = mc;
            }
        }

        Ok(dest)
    }

    pub fn open(path: &Path) -> Result<Arc<Self>, AppError> {
        let mut conn = Connection::open(path)?;

        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "cache_size", -64000)?;
        conn.pragma_update(None, "busy_timeout", 30000)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        Self::apply_schema(&mut conn)?;

        let conn = Arc::new(Mutex::new(conn));

        let (tx, rx) = sync_channel::<StatusUpdate>(10_000);
        let writer_conn = Arc::clone(&conn);

        let is_broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let is_broken_writer = Arc::clone(&is_broken);
        let db_dir = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
        let writer_db_dir = db_dir.clone();

        let writer_handle = thread::spawn(move || {
            Self::writer_loop(writer_conn, rx, is_broken_writer, writer_db_dir);
        });

        let db = Arc::new(Self {
            conn,
            writer_tx: tx,
            writer_handle: Some(writer_handle),
            is_broken,
            db_dir,
        });

        db.recover_interrupted_processing()?;

        Ok(db)
    }

    fn apply_schema(conn: &mut Connection) -> Result<(), AppError> {
        let tx = conn.transaction()?;
        tx.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS media_files (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL,
                filename TEXT NOT NULL,
                extension TEXT NOT NULL,
                size INTEGER NOT NULL,
                status INTEGER NOT NULL DEFAULT 0,
                json_path TEXT,
                match_confidence INTEGER,
                match_tier INTEGER,
                error_message TEXT,
                metadata_written INTEGER DEFAULT 0,
                has_live_video INTEGER DEFAULT 0,
                UNIQUE(path, filename)
            );
            CREATE INDEX IF NOT EXISTS idx_status ON media_files(status);
            CREATE INDEX IF NOT EXISTS idx_media_status_id ON media_files(status, id);
            CREATE INDEX IF NOT EXISTS idx_filename ON media_files(filename);

            CREATE TABLE IF NOT EXISTS json_files (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL,
                filename TEXT NOT NULL,
                full_path TEXT NOT NULL UNIQUE,
                processed INTEGER DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_json_filename ON json_files(filename);

            CREATE TABLE IF NOT EXISTS processing_state (
                key TEXT PRIMARY KEY,
                value TEXT
            );

            CREATE TABLE IF NOT EXISTS run_config (
                key TEXT PRIMARY KEY,
                value TEXT
            );
            ",
        )?;
        tx.commit()?;
        Ok(())
    }

    fn writer_loop(
        conn: Arc<Mutex<Connection>>,
        rx: Receiver<StatusUpdate>,
        is_broken: Arc<std::sync::atomic::AtomicBool>,
        db_dir: PathBuf,
    ) {
        let mut batch = Vec::new();

        loop {
            // Block until we get at least one update (fixing busy-poll flaw)
            let update = match rx.recv() {
                Ok(u) => u,
                Err(_) => break, // Channel disconnected
            };

            let mut terminate = false;
            let mut flush_tx = None;

            match update {
                StatusUpdate::Terminate => terminate = true,
                StatusUpdate::Flush(tx) => flush_tx = Some(tx),
                _ => batch.push(update),
            }

            if !terminate && flush_tx.is_none() {
                // Try to drain up to 200 items immediately
                while batch.len() < 200 {
                    match rx.try_recv() {
                        Ok(StatusUpdate::Terminate) => {
                            terminate = true;
                            break;
                        }
                        Ok(StatusUpdate::Flush(tx)) => {
                            flush_tx = Some(tx);
                            break;
                        }
                        Ok(update) => batch.push(update),
                        Err(_) => break, // Empty
                    }
                }
            }

            if !batch.is_empty() {
                let mut success = false;
                let mut retries = 0;
                let mut delay = 50;

                while !success && retries < 15 {
                    // Max ~32 seconds with exponential backoff
                    if let Ok(mut lock) = conn.lock() {
                        if let Ok(tx) = lock.transaction() {
                            let mut local_success = false;
                            {
                                if let Ok(mut stmt) = tx.prepare("UPDATE media_files SET status = ?1, error_message = ?2 WHERE id = ?3") {
                                    let mut exec_ok = true;
                                    for item in &batch {
                                        let res = match item {
                                            StatusUpdate::Completed(id) => {
                                                stmt.execute(params![FileStatus::Completed as u8, rusqlite::types::Null, id])
                                            }
                                            StatusUpdate::Error(id, msg) => {
                                                stmt.execute(params![FileStatus::Error as u8, msg, id])
                                            }
                                            StatusUpdate::Skipped(id, msg) => {
                                                stmt.execute(params![FileStatus::Skipped as u8, msg, id])
                                            }
                                            _ => Ok(0),
                                        };
                                        if let Err(e) = res {
                                            warn!("Failed executing status update in batch: {}", e);
                                            exec_ok = false;
                                            break;
                                        }
                                    }
                                    if exec_ok {
                                        local_success = true;
                                    }
                                }
                            }
                            if local_success && tx.commit().is_ok() {
                                success = true;
                            }
                        }
                    }
                    if !success {
                        retries += 1;
                        std::thread::sleep(std::time::Duration::from_millis(delay));
                        delay = std::cmp::min(delay * 2, 5000);
                    }
                }

                if !success {
                    // Fall back to individual statement execution so one malformed row
                    // does not poison the entire batch and break the database.
                    if let Ok(lock) = conn.lock() {
                        let mut failed_items = Vec::new();
                        let mut succeeded_count = 0usize;
                        for item in &batch {
                            let res = match item {
                                StatusUpdate::Completed(id) => lock.execute(
                                    "UPDATE media_files SET status = ?1, error_message = ?2 WHERE id = ?3",
                                    params![FileStatus::Completed as u8, rusqlite::types::Null, id],
                                ),
                                StatusUpdate::Error(id, msg) => lock.execute(
                                    "UPDATE media_files SET status = ?1, error_message = ?2 WHERE id = ?3",
                                    params![FileStatus::Error as u8, msg, id],
                                ),
                                StatusUpdate::Skipped(id, msg) => lock.execute(
                                    "UPDATE media_files SET status = ?1, error_message = ?2 WHERE id = ?3",
                                    params![FileStatus::Skipped as u8, msg, id],
                                ),
                                _ => Ok(0),
                            };
                            if let Err(e) = res {
                                match item {
                                    StatusUpdate::Completed(id) => {
                                        warn!(
                                            "Individual update failed for Completed({}): {}",
                                            id, e
                                        );
                                        failed_items.push(RecoverableUpdate {
                                            id: *id,
                                            status: FileStatus::Completed,
                                            error_message: None,
                                        })
                                    }
                                    StatusUpdate::Error(id, msg) => {
                                        warn!("Individual update failed for Error({}): {}", id, e);
                                        failed_items.push(RecoverableUpdate {
                                            id: *id,
                                            status: FileStatus::Error,
                                            error_message: Some(msg.clone()),
                                        })
                                    }
                                    StatusUpdate::Skipped(id, msg) => {
                                        warn!(
                                            "Individual update failed for Skipped({}): {}",
                                            id, e
                                        );
                                        failed_items.push(RecoverableUpdate {
                                            id: *id,
                                            status: FileStatus::Skipped,
                                            error_message: Some(msg.clone()),
                                        })
                                    }
                                    _ => {}
                                }
                            } else {
                                succeeded_count += 1;
                            }
                        }

                        // Only treat fallback as healthy recovery when at least one row succeeded.
                        // If every row failed, leave `success = false` so persistent-failure
                        // dormancy activates and writes the failed batch once to recovery JSONL.
                        if succeeded_count > 0 {
                            if !failed_items.is_empty() {
                                let recovery_path = db_dir.join("failed_batch.json");
                                if let Ok(mut f) = std::fs::OpenOptions::new()
                                    .create(true)
                                    .append(true)
                                    .open(&recovery_path)
                                {
                                    use std::io::Write;
                                    for item in &failed_items {
                                        if let Ok(json) = serde_json::to_string(item) {
                                            let _ = writeln!(f, "{}", json);
                                        }
                                    }
                                }
                            }
                            success = true;
                        }
                    }
                }

                if !success {
                    tracing::error!(
                        "Persistent DB failure. Halting state writer to prevent data loss."
                    );
                    is_broken.store(true, std::sync::atomic::Ordering::SeqCst);

                    // Convert batch to recoverable format
                    let mut recovery_items = Vec::new();
                    for item in &batch {
                        match item {
                            StatusUpdate::Completed(id) => recovery_items.push(RecoverableUpdate {
                                id: *id,
                                status: FileStatus::Completed,
                                error_message: None,
                            }),
                            StatusUpdate::Error(id, msg) => {
                                recovery_items.push(RecoverableUpdate {
                                    id: *id,
                                    status: FileStatus::Error,
                                    error_message: Some(msg.clone()),
                                })
                            }
                            StatusUpdate::Skipped(id, msg) => {
                                recovery_items.push(RecoverableUpdate {
                                    id: *id,
                                    status: FileStatus::Skipped,
                                    error_message: Some(msg.clone()),
                                })
                            }
                            _ => {}
                        }
                    }

                    let recovery_path = db_dir.join("failed_batch.json");
                    let mut file = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&recovery_path);

                    if let Ok(ref mut f) = file {
                        use std::io::Write;
                        for item in &recovery_items {
                            if let Ok(json) = serde_json::to_string(item) {
                                let _ = writeln!(f, "{}", json);
                            }
                        }
                    }

                    if let Some(tx) = flush_tx {
                        let _ = tx.send(Err("Persistent database failure".to_string()));
                    }

                    // Enter dormant loop, streaming to file if available, otherwise drop safely
                    while let Ok(msg) = rx.recv() {
                        match msg {
                            StatusUpdate::Terminate => break,
                            StatusUpdate::Flush(tx) => {
                                let _ = tx.send(Err("Persistent database failure".to_string()));
                            }
                            StatusUpdate::Completed(id) => {
                                if let Ok(ref mut f) = file {
                                    use std::io::Write;
                                    let item = RecoverableUpdate {
                                        id,
                                        status: FileStatus::Completed,
                                        error_message: None,
                                    };
                                    if let Ok(json) = serde_json::to_string(&item) {
                                        let _ = writeln!(f, "{}", json);
                                    }
                                }
                            }
                            StatusUpdate::Error(id, err_msg) => {
                                if let Ok(ref mut f) = file {
                                    use std::io::Write;
                                    let item = RecoverableUpdate {
                                        id,
                                        status: FileStatus::Error,
                                        error_message: Some(err_msg),
                                    };
                                    if let Ok(json) = serde_json::to_string(&item) {
                                        let _ = writeln!(f, "{}", json);
                                    }
                                }
                            }
                            StatusUpdate::Skipped(id, err_msg) => {
                                if let Ok(ref mut f) = file {
                                    use std::io::Write;
                                    let item = RecoverableUpdate {
                                        id,
                                        status: FileStatus::Skipped,
                                        error_message: Some(err_msg),
                                    };
                                    if let Ok(json) = serde_json::to_string(&item) {
                                        let _ = writeln!(f, "{}", json);
                                    }
                                }
                            }
                        }
                    }

                    break;
                }
                batch.clear();
            }

            if let Some(tx) = flush_tx {
                let _ = tx.send(Ok(()));
            }

            if terminate {
                break;
            }
        }
    }

    pub fn insert_media_batch(&self, files: &[MediaFileInsert]) -> Result<(), AppError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO media_files (path, filename, extension, size) VALUES (?1, ?2, ?3, ?4)"
            )?;
            for file in files {
                stmt.execute(params![file.path, file.filename, file.extension, file.size])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn insert_json_batch(&self, files: &[JsonEntry]) -> Result<(), AppError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO json_files (path, filename, full_path) VALUES (?1, ?2, ?3)",
            )?;
            for file in files {
                let full = file.path.to_storage_string();
                stmt.execute(params![file.path, file.filename, full])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn load_all_json(&self) -> Result<Vec<JsonEntry>, AppError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare("SELECT id, path, filename FROM json_files")?;

        let iter = stmt.query_map([], |row| {
            Ok(JsonEntry {
                id: row.get(0)?,
                path: row.get(1)?,
                filename: row.get(2)?,
            })
        })?;

        let mut res = Vec::new();
        for row in iter {
            res.push(row?);
        }
        Ok(res)
    }

    pub fn load_pending_media_batch(
        &self,
        last_id: Option<FileId>,
        limit: usize,
    ) -> Result<Vec<MediaFile>, AppError> {
        // Implementation fixing the SQLite OFFSET flaw by using keyset pagination (id > ?)
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let last = last_id.unwrap_or(-1);
        let mut stmt = conn.prepare(
            "SELECT id, path, filename, extension, size, status, json_path, match_confidence, match_tier, error_message, has_live_video 
             FROM media_files 
             WHERE status = ?1 AND id > ?2 
             ORDER BY id ASC 
             LIMIT ?3"
        )?;

        let iter = stmt.query_map(params![FileStatus::Pending, last, limit], |row| {
            Ok(MediaFile {
                id: row.get(0)?,
                path: row.get(1)?,
                filename: row.get(2)?,
                extension: row.get(3)?,
                size: row.get(4)?,
                status: row.get(5)?,
                json_path: row.get(6)?,
                match_confidence: row.get(7)?,
                match_tier: row.get(8)?,
                error_message: row.get(9)?,
                has_live_video: row.get::<_, bool>(10)?,
            })
        })?;

        let mut res = Vec::with_capacity(limit);
        for row in iter {
            res.push(row?);
        }
        Ok(res)
    }

    pub fn get_all_terminal_results(&self) -> Result<Vec<MediaFile>, AppError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT id, path, filename, extension, size, status, json_path, match_confidence, match_tier, error_message, has_live_video 
             FROM media_files 
             WHERE status IN (3, 5, 6, 7)
             ORDER BY id ASC"
        )?;

        let iter = stmt.query_map([], |row| {
            Ok(MediaFile {
                id: row.get(0)?,
                path: row.get(1)?,
                filename: row.get(2)?,
                extension: row.get(3)?,
                size: row.get(4)?,
                status: row.get(5)?,
                json_path: row.get(6)?,
                match_confidence: row.get(7)?,
                match_tier: row.get(8)?,
                error_message: row.get(9)?,
                has_live_video: row.get::<_, bool>(10)?,
            })
        })?;

        let mut res = Vec::new();
        for row in iter {
            res.push(row?);
        }
        Ok(res)
    }

    pub fn load_ready_media_batch(
        &self,
        last_id: Option<FileId>,
        limit: usize,
    ) -> Result<Vec<MediaFile>, AppError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let last = last_id.unwrap_or(-1);
        let mut stmt = conn.prepare(
            "SELECT id, path, filename, extension, size, status, json_path, match_confidence, match_tier, error_message, has_live_video 
             FROM media_files 
             WHERE status IN (?1, ?2, ?3) AND id > ?4 
             ORDER BY id ASC 
             LIMIT ?5"
        )?;

        let iter = stmt.query_map(
            params![
                FileStatus::Matched,
                FileStatus::MatchedLowConfidence,
                FileStatus::Unmatched,
                last,
                limit
            ],
            |row| {
                Ok(MediaFile {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    filename: row.get(2)?,
                    extension: row.get(3)?,
                    size: row.get(4)?,
                    status: row.get(5)?,
                    json_path: row.get(6)?,
                    match_confidence: row.get(7)?,
                    match_tier: row.get(8)?,
                    error_message: row.get(9)?,
                    has_live_video: row.get::<_, bool>(10)?,
                })
            },
        )?;

        let mut res = Vec::with_capacity(limit);
        for row in iter {
            res.push(row?);
        }
        Ok(res)
    }

    pub fn get_total_media_count(&self) -> Result<u64, AppError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM media_files", [], |r| r.get(0))
            .unwrap_or(0);
        Ok(total.max(0) as u64)
    }

    pub fn apply_match_batch(&self, results: &[MatchResult]) -> Result<(), AppError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "UPDATE media_files SET json_path = ?1, match_confidence = ?2, match_tier = ?3, status = ?4, has_live_video = ?5 WHERE id = ?6"
            )?;
            for r in results {
                stmt.execute(params![
                    r.json_path,
                    r.match_confidence,
                    r.match_tier,
                    r.status,
                    r.has_live_video,
                    r.id
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_total_pending_size(&self) -> Result<u64, AppError> {
        self.get_total_pending_size_for_mode(false)
    }

    /// Returns total bytes of pending/ready files that require destination disk space.
    /// In `in_place` mode, only ZIP entries (`Z:...`) require extraction space; real files
    /// are updated in-place.
    pub fn get_total_pending_size_for_mode(&self, in_place: bool) -> Result<u64, AppError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let sql = if in_place {
            "SELECT SUM(size) FROM media_files WHERE status IN (?1, ?2, ?3) AND path LIKE 'Z:%'"
        } else {
            "SELECT SUM(size) FROM media_files WHERE status IN (?1, ?2, ?3)"
        };
        let mut stmt = conn.prepare(sql)?;
        let size: Option<i64> = stmt.query_row(
            params![
                FileStatus::Matched as u8,
                FileStatus::MatchedLowConfidence as u8,
                FileStatus::Unmatched as u8
            ],
            |row| row.get(0),
        )?;
        Ok(size.unwrap_or(0).max(0) as u64)
    }

    pub fn try_mark_processing(&self, file_id: FileId) -> Result<bool, AppError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let updated = conn.execute(
            "UPDATE media_files SET status = ?1 WHERE id = ?2 AND status IN (?3, ?4, ?5)",
            params![
                FileStatus::Processing,
                file_id,
                FileStatus::Matched,
                FileStatus::MatchedLowConfidence,
                FileStatus::Unmatched
            ],
        )?;
        Ok(updated == 1)
    }

    pub fn try_mark_batch_processing(&self, file_ids: &[FileId]) -> Result<(), AppError> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "UPDATE media_files SET status = ?1 WHERE id = ?2 AND status IN (?3, ?4, ?5)",
            )?;
            for &id in file_ids {
                stmt.execute(params![
                    FileStatus::Processing,
                    id,
                    FileStatus::Matched,
                    FileStatus::MatchedLowConfidence,
                    FileStatus::Unmatched
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn recover_interrupted_processing(&self) -> Result<usize, AppError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let updated = conn.execute(
            "UPDATE media_files 
             SET status = CASE 
                 WHEN match_confidence = 100 THEN ?1 
                 WHEN json_path IS NOT NULL THEN ?2 
                 ELSE ?3 
             END 
             WHERE status = ?4",
            params![
                FileStatus::Matched as u8,
                FileStatus::MatchedLowConfidence as u8,
                FileStatus::Unmatched as u8,
                FileStatus::Processing as u8,
            ],
        )?;
        if updated > 0 {
            tracing::info!(
                "Recovered {} files from interrupted Processing state",
                updated
            );
        }
        Ok(updated)
    }

    pub fn enqueue_status_update(&self, update: StatusUpdate) -> Result<(), AppError> {
        let is_term = matches!(update, StatusUpdate::Terminate);
        if !is_term && self.is_broken.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(AppError::State(
                "State database is permanently broken".into(),
            ));
        }
        self.writer_tx
            .send(update)
            .map_err(|_| AppError::State("Writer thread disconnected".into()))
    }

    pub fn flush(&self) -> Result<(), AppError> {
        if self.is_broken.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(AppError::State(
                "State database is permanently broken".into(),
            ));
        }
        let (tx, rx) = sync_channel(1);
        self.enqueue_status_update(StatusUpdate::Flush(tx))?;
        match rx.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(AppError::State(e)),
            Err(_) => Err(AppError::State("Writer thread died".into())),
        }
    }

    pub fn has_recovery_data(&self) -> bool {
        self.db_dir.join("failed_batch.json").exists()
    }

    pub fn apply_recovery_data(&self) -> Result<(), AppError> {
        let recovery_path = self.db_dir.join("failed_batch.json");
        if !recovery_path.exists() {
            return Ok(());
        }
        let json = std::fs::read_to_string(&recovery_path).map_err(AppError::Io)?;
        let items: Vec<RecoverableUpdate> = match serde_json::from_str(&json) {
            Ok(arr) => arr, // Legacy format
            Err(_) => json
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect(), // JSONL format
        };

        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        {
            let mut stmt =
                tx.prepare("UPDATE media_files SET status = ?1, error_message = ?2 WHERE id = ?3")?;
            for item in items {
                stmt.execute(params![item.status as u8, item.error_message, item.id])?;
            }
        }
        tx.commit()?;
        std::fs::remove_file(recovery_path).map_err(AppError::Io)?;
        Ok(())
    }
}

impl Drop for StateDatabase {
    fn drop(&mut self) {
        let _ = self.flush();
        let _ = self.enqueue_status_update(StatusUpdate::Terminate);
        if let Some(handle) = self.writer_handle.take() {
            let _ = handle.join();
        }
        if let Ok(conn) = self.conn.lock() {
            let _ = conn.execute("PRAGMA wal_checkpoint(TRUNCATE)", []);
        }
    }
}

pub fn get_recent_runs(db_dir: &Path) -> Vec<RecentRun> {
    let mut runs = Vec::new();

    // Scan for state_*.db files in the data directory
    if let Ok(entries) = std::fs::read_dir(db_dir) {
        let mut paths: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.extension().is_some_and(|ext| ext == "db")
                    && p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("state_"))
            })
            .collect();

        // Sort by modified time descending
        paths.sort_by(|a, b| {
            let mtime_a = a
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let mtime_b = b
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            mtime_b.cmp(&mtime_a)
        });

        for path in paths {
            if let Ok(conn) = Connection::open(&path) {
                // Ignore errors inside loop so we don't abort on one bad DB
                let mut title = "Takeout Restoration".to_string();
                let mut is_inplace = false;

                if let Ok(mut stmt) =
                    conn.prepare("SELECT value FROM run_config WHERE key = 'contract_processing'")
                {
                    if let Ok(mut rows) = stmt.query([]) {
                        if let Ok(Some(row)) = rows.next() {
                            if let Ok(proc_str) = row.get::<_, String>(0) {
                                if let Ok(val) =
                                    serde_json::from_str::<serde_json::Value>(&proc_str)
                                {
                                    if val.get("output_mode").and_then(|v| v.as_str())
                                        == Some("in-place")
                                    {
                                        is_inplace = true;
                                    }
                                }
                            }
                        }
                    }
                }

                if is_inplace {
                    title = "Takeout Restoration (In-Place)".to_string();
                } else if let Ok(mut stmt) =
                    conn.prepare("SELECT value FROM run_config WHERE key = 'destination'")
                {
                    if let Ok(mut rows) = stmt.query([]) {
                        if let Ok(Some(row)) = rows.next() {
                            if let Ok(dest_str) = row.get::<_, String>(0) {
                                let dest_path = PathBuf::from(&dest_str);
                                if let Some(dest_name) = dest_path.file_name() {
                                    let name = dest_name.to_string_lossy();
                                    if name.starts_with('.')
                                        || name.contains("tmp")
                                        || name.contains("Tmp")
                                    {
                                        title = "Takeout Restoration".to_string();
                                    } else {
                                        title = format!("Restore to '{}'", name);
                                    }
                                }
                            }
                        }
                    }
                }

                let mut completed = 0;
                let mut total = 0;

                if let Ok(mut stmt) =
                    conn.prepare("SELECT status, COUNT(*) FROM media_files GROUP BY status")
                {
                    if let Ok(mut rows) = stmt.query([]) {
                        while let Ok(Some(row)) = rows.next() {
                            if let Ok(status_int) = row.get::<_, i64>(0) {
                                if let Ok(count) = row.get::<_, i64>(1) {
                                    total += count as usize;
                                    // Terminal states: Completed(5), Error(6), Skipped(7)
                                    if status_int == 5 || status_int == 6 || status_int == 7 {
                                        completed += count as usize;
                                    }
                                }
                            }
                        }
                    }
                }

                if total == 0 {
                    continue; // Skip empty DBs
                }

                let pct = ((completed as f64 / total as f64) * 100.0) as u32;

                let mtime = path
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                let dt: chrono::DateTime<chrono::Local> = mtime.into();
                let last_active = dt.format("%Y-%m-%d %H:%M").to_string();

                let id = path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();

                let has_recovery_data = path
                    .parent()
                    .map(|p| p.join("failed_batch.json").exists())
                    .unwrap_or(false);

                runs.push(RecentRun {
                    id,
                    title,
                    last_active,
                    percent_complete: pct,
                    completed_files: completed,
                    total_files: total,
                    has_recovery_data,
                });
            }
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_file_path_serialization() {
        let real = FilePath::Real {
            base_components: 2,
            abs: PathBuf::from("/test/path.jpg"),
        };
        let sql = real.to_sql().unwrap();
        if let ToSqlOutput::Owned(rusqlite::types::Value::Text(s)) = sql {
            assert_eq!(s, "R:2|/test/path.jpg");
        }

        // Test FromSql deserialization
        let legacy_str = "R:/home/user/photo.jpg";
        let parsed_legacy = FilePath::column_result(ValueRef::Text(legacy_str.as_bytes())).unwrap();
        assert_eq!(
            parsed_legacy,
            FilePath::Real {
                base_components: 0,
                abs: PathBuf::from("/home/user/photo.jpg")
            }
        );

        let legacy_pipe_str = "R:/home/user/Google|Photos/photo.jpg";
        let parsed_legacy_pipe =
            FilePath::column_result(ValueRef::Text(legacy_pipe_str.as_bytes())).unwrap();
        assert_eq!(
            parsed_legacy_pipe,
            FilePath::Real {
                base_components: 0,
                abs: PathBuf::from("/home/user/Google|Photos/photo.jpg")
            }
        );

        let new_str = "R:4|/home/user/Google|Photos/photo.jpg"; // Linux path with '|'
        let parsed_new = FilePath::column_result(ValueRef::Text(new_str.as_bytes())).unwrap();
        assert_eq!(
            parsed_new,
            FilePath::Real {
                base_components: 4,
                abs: PathBuf::from("/home/user/Google|Photos/photo.jpg")
            }
        );

        let zip = FilePath::zip(PathBuf::from("/test.zip"), "in/zip.jpg".to_string()).unwrap();
        let sql_zip = zip.to_sql().unwrap();
        if let ToSqlOutput::Owned(rusqlite::types::Value::Text(s)) = sql_zip {
            assert_eq!(s, "Z:/test.zip|in/zip.jpg");
        }
    }

    #[test]
    fn test_state_db_lifecycle_and_writer() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = StateDatabase::open(&db_path).unwrap();

        let files = vec![MediaFileInsert {
            path: FilePath::Real {
                base_components: 0,
                abs: PathBuf::from("a.jpg"),
            },
            filename: "a.jpg".to_string(),
            extension: ".jpg".to_string(),
            size: 100,
        }];
        db.insert_media_batch(&files).unwrap();

        let pending = db.load_pending_media_batch(None, 10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].status, FileStatus::Pending);

        db.enqueue_status_update(StatusUpdate::Completed(pending[0].id))
            .unwrap();
        db.flush().unwrap();

        let processed = db.load_ready_media_batch(None, 10).unwrap();
        assert!(processed.is_empty());
    }

    #[test]
    fn test_retry_on_transient_failure() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_retry.db");
        let db = StateDatabase::open(&db_path).unwrap();

        // Insert a file
        let files = vec![MediaFileInsert {
            path: FilePath::Real {
                base_components: 0,
                abs: PathBuf::from("a.jpg"),
            },
            filename: "a.jpg".to_string(),
            extension: ".jpg".to_string(),
            size: 100,
        }];
        db.insert_media_batch(&files).unwrap();
        let pending = db.load_pending_media_batch(None, 10).unwrap();
        let file_id = pending[0].id;
        db.try_mark_processing(file_id).unwrap();

        // Now, we sabotage the database by dropping the table from the main thread connection!
        // The background writer will fail to prepare the UPDATE statement.
        db.conn
            .lock()
            .unwrap()
            .execute("DROP TABLE media_files", [])
            .unwrap();

        // Enqueue a status update. The writer will try to process it, fail, and enter its 100-retry loop (5 seconds).
        db.enqueue_status_update(StatusUpdate::Completed(file_id))
            .unwrap();

        // Let the writer thread spin and fail a few times
        std::thread::sleep(std::time::Duration::from_millis(300));

        // Recreate the table and re-insert the row to allow the writer to recover
        // We use INTEGER for status to match ToSql impl
        db.conn
            .lock()
            .unwrap()
            .execute(
                "CREATE TABLE media_files (
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL UNIQUE,
                filename TEXT NOT NULL,
                extension TEXT NOT NULL,
                size INTEGER NOT NULL,
                status INTEGER NOT NULL DEFAULT 0,
                error_message TEXT,
                taken_timestamp INTEGER
            )",
                [],
            )
            .unwrap();
        db.conn.lock().unwrap().execute(
            "INSERT INTO media_files (id, path, filename, extension, size, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![file_id, "R:a.jpg", "a.jpg", ".jpg", 100, FileStatus::Processing as u8],
        ).unwrap();

        // Flush ensures the writer successfully processed our update.
        // If the batch was dropped earlier, the status would remain 'Processing' (4).
        db.flush().unwrap();

        // Check if the recovery succeeded and the status was updated to Completed!
        let status: u8 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT status FROM media_files WHERE id = ?1",
                params![file_id],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(
            status,
            FileStatus::Completed as u8,
            "Writer should have successfully retried and applied the update"
        );
    }

    #[test]
    fn test_persistent_failure_dormancy() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_persistent.db");
        let db = StateDatabase::open(&db_path).unwrap();

        let files = vec![MediaFileInsert {
            path: FilePath::Real {
                base_components: 0,
                abs: PathBuf::from("b.jpg"),
            },
            filename: "b.jpg".to_string(),
            extension: ".jpg".to_string(),
            size: 100,
        }];
        db.insert_media_batch(&files).unwrap();
        let pending = db.load_pending_media_batch(None, 10).unwrap();
        let file_id = pending[0].id;

        // Sabotage permanently
        db.conn
            .lock()
            .unwrap()
            .execute("DROP TABLE media_files", [])
            .unwrap();

        db.enqueue_status_update(StatusUpdate::Completed(file_id))
            .unwrap();

        // Flush MUST report persistent database failure and activate dormancy
        assert!(
            db.flush().is_err(),
            "Persistent DB failure must fail flush() and enter dormant mode"
        );
        assert!(
            db.is_broken.load(std::sync::atomic::Ordering::SeqCst),
            "is_broken flag must be set when all individual fallback updates fail"
        );

        // Drop db to terminate writer loop cleanly
        drop(db);

        // Let's create a fake recovery file and test apply_recovery_data
        let recovery_path = db_path.parent().unwrap().join("failed_batch.json");
        let fake_data = vec![RecoverableUpdate {
            id: file_id,
            status: FileStatus::Error,
            error_message: Some("test error".into()),
        }];
        std::fs::write(&recovery_path, serde_json::to_string(&fake_data).unwrap()).unwrap();

        let db2 = StateDatabase::open(&db_path).unwrap();
        db2.conn.lock().unwrap().execute(
            "INSERT INTO media_files (id, path, filename, extension, size, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![file_id, "R:b.jpg", "b.jpg", ".jpg", 100, FileStatus::Processing as u8],
        ).unwrap();
        assert!(db2.has_recovery_data());

        db2.apply_recovery_data().unwrap();

        assert!(!db2.has_recovery_data());
        let status: u8 = db2
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT status FROM media_files WHERE id = ?1",
                params![file_id],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(status, FileStatus::Error as u8);
    }

    #[test]
    fn test_res_001_dormant_loop_jsonl() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_res001.db");

        let db = StateDatabase::open(&db_path).unwrap();
        let files = vec![
            MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("a"),
                },
                filename: "a".to_string(),
                extension: "".to_string(),
                size: 0,
            },
            MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("b"),
                },
                filename: "b".to_string(),
                extension: "".to_string(),
                size: 0,
            },
        ];
        db.insert_media_batch(&files).unwrap();

        // Write JSONL format
        let recovery_path = db_path.parent().unwrap().join("failed_batch.json");
        let jsonl = r#"{"id":1,"status":"Completed","error_message":null}
{"id":2,"status":"Error","error_message":"disk full"}"#;
        std::fs::write(&recovery_path, jsonl).unwrap();

        assert!(db.has_recovery_data());
        db.apply_recovery_data().unwrap();

        let pending = db.load_pending_media_batch(None, 10).unwrap();
        // Since both were updated (one completed, one error), pending should be 0.
        assert_eq!(pending.len(), 0);
    }

    #[test]
    fn test_res_001_jsonl_edge_cases() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_res001_edge.db");
        let db = StateDatabase::open(&db_path).unwrap();

        let files = vec![
            MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("a"),
                },
                filename: "a".to_string(),
                extension: "".to_string(),
                size: 0,
            },
            MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("b"),
                },
                filename: "b".to_string(),
                extension: "".to_string(),
                size: 0,
            },
            MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("c"),
                },
                filename: "c".to_string(),
                extension: "".to_string(),
                size: 0,
            },
            MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("d"),
                },
                filename: "d".to_string(),
                extension: "".to_string(),
                size: 0,
            },
        ];
        db.insert_media_batch(&files).unwrap();

        let recovery_path = db_path.parent().unwrap().join("failed_batch.json");

        // 1. Test empty recovery file
        std::fs::write(&recovery_path, "").unwrap();
        assert!(db.has_recovery_data());
        db.apply_recovery_data().unwrap(); // Should not fail, just does nothing

        // 2. Test JSONL with truncated line, duplicates, and malformed lines
        let jsonl = r#"{"id":1,"status":"Completed","error_message":null}
{"id":2,"status":"Error","error_message":"first"}
{"id":2,"status":"Error","error_message":"second"}
{"id":3,"status":"Skipped"
{"id":4,"status":"Completed","error_message":null}
{"id":5,"status":"Completed""#; // truncated crash during append

        std::fs::write(&recovery_path, jsonl).unwrap();
        db.apply_recovery_data().unwrap();

        let conn = db.conn.lock().unwrap();

        let status1: u8 = conn
            .query_row("SELECT status FROM media_files WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status1, FileStatus::Completed as u8);

        let msg2: String = conn
            .query_row(
                "SELECT error_message FROM media_files WHERE id = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(msg2, "second");

        let status3: u8 = conn
            .query_row("SELECT status FROM media_files WHERE id = 3", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status3, 0); // Pending

        let status4: u8 = conn
            .query_row("SELECT status FROM media_files WHERE id = 4", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status4, FileStatus::Completed as u8);
    }

    #[test]
    fn test_res_001_recovery_file_cleanup() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_res001_cleanup.db");
        let db = StateDatabase::open(&db_path).unwrap();

        let files = vec![MediaFileInsert {
            path: FilePath::Real {
                base_components: 0,
                abs: PathBuf::from("a"),
            },
            filename: "a".to_string(),
            extension: "".to_string(),
            size: 0,
        }];
        db.insert_media_batch(&files).unwrap();

        let recovery_path = db_path.parent().unwrap().join("failed_batch.json");

        // 1. Create failed_batch.json with several valid entries.
        let jsonl = r#"{"id":1,"status":"Completed","error_message":null}"#;
        std::fs::write(&recovery_path, jsonl).unwrap();

        assert!(db.has_recovery_data());

        // 2. Call apply_recovery_data().
        db.apply_recovery_data().unwrap();

        // 3. Verify the SQLite updates succeed.
        let conn = db.conn.lock().unwrap();
        let status1: u8 = conn
            .query_row("SELECT status FROM media_files WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status1, FileStatus::Completed as u8);

        // Drop the lock and database explicitly to close the connection before restarting
        drop(conn);
        drop(std::sync::Arc::into_inner(db).unwrap());

        // 4. Verify failed_batch.json is deleted.
        assert!(!recovery_path.exists());

        // 5. Restart StateDatabase.
        let db2 = StateDatabase::open(&db_path).unwrap();

        // 6. Verify has_recovery_data() == false.
        assert!(!db2.has_recovery_data());

        // 7. Verify applying recovery again is a no-op.
        db2.apply_recovery_data().unwrap(); // Should just return Ok(()) silently
    }

    #[test]
    fn test_state_machine_transitions_and_enforcement() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_fsm.db");
        let db = StateDatabase::open(&db_path).unwrap();

        let files = vec![MediaFileInsert {
            path: FilePath::Real {
                base_components: 0,
                abs: PathBuf::from("fsm.jpg"),
            },
            filename: "fsm.jpg".to_string(),
            extension: ".jpg".to_string(),
            size: 500,
        }];
        db.insert_media_batch(&files).unwrap();

        let pending = db.load_pending_media_batch(None, 10).unwrap();
        assert_eq!(pending.len(), 1);
        let id = pending[0].id;
        assert_eq!(pending[0].status, FileStatus::Pending);

        // 1. Pending cannot be claimed directly before matching
        let marked_from_pending = db.try_mark_processing(id).unwrap();
        assert!(
            !marked_from_pending,
            "Cannot transition directly from Pending to Processing"
        );

        // 2. Perform match batch (Pending -> Matched)
        let results = vec![crate::state_db::MatchResult {
            id,
            json_path: None,
            match_confidence: Some(100),
            match_tier: Some(1),
            status: FileStatus::Matched,
            has_live_video: false,
        }];
        db.apply_match_batch(&results).unwrap();

        // 3. Matched can be claimed (Matched -> Processing)
        let marked_from_matched = db.try_mark_processing(id).unwrap();
        assert!(
            marked_from_matched,
            "Must transition from Matched to Processing"
        );

        // 4. Double claim fails (Processing -> Processing invalid)
        let double_claim = db.try_mark_processing(id).unwrap();
        assert!(!double_claim, "Cannot claim an already processing file");

        // 5. Complete processing (Processing -> Completed via writer)
        db.enqueue_status_update(StatusUpdate::Completed(id))
            .unwrap();
        db.flush().unwrap();

        // 6. Terminal state cannot be claimed again (Completed -> Processing invalid)
        let claim_completed = db.try_mark_processing(id).unwrap();
        assert!(
            !claim_completed,
            "Cannot claim a file in terminal Completed status"
        );
    }

    #[test]
    fn test_p0_006_dormant_writer_allows_terminate_and_joins_cleanly() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_dormant_shutdown.db");
        let db = StateDatabase::open(&db_path).unwrap();

        // Simulate database persistent failure by setting is_broken = true
        db.is_broken
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // StatusUpdate::Terminate must bypass the is_broken check
        let term_res = db.enqueue_status_update(StatusUpdate::Terminate);
        assert!(
            term_res.is_ok(),
            "StatusUpdate::Terminate must succeed even when database is marked broken"
        );

        // Dropping StateDatabase should now join writer_handle immediately without hanging!
        drop(db);
    }

    #[test]
    fn test_total_media_count_includes_matched_and_unmatched() {
        let dir = tempdir().unwrap();
        let db = StateDatabase::open(&dir.path().join("count.db")).unwrap();
        let files = vec![
            MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("a.jpg"),
                },
                filename: "a.jpg".into(),
                extension: ".jpg".into(),
                size: 100,
            },
            MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("b.jpg"),
                },
                filename: "b.jpg".into(),
                extension: ".jpg".into(),
                size: 200,
            },
            MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("c.jpg"),
                },
                filename: "c.jpg".into(),
                extension: ".jpg".into(),
                size: 300,
            },
        ];
        db.insert_media_batch(&files).unwrap();
        let pending = db.load_pending_media_batch(None, 10).unwrap();
        db.apply_match_batch(&[
            MatchResult {
                id: pending[0].id,
                json_path: None,
                match_confidence: Some(100),
                match_tier: Some(1),
                status: FileStatus::Matched,
                has_live_video: false,
            },
            MatchResult {
                id: pending[1].id,
                json_path: None,
                match_confidence: Some(80),
                match_tier: Some(6),
                status: FileStatus::MatchedLowConfidence,
                has_live_video: false,
            },
            MatchResult {
                id: pending[2].id,
                json_path: None,
                match_confidence: None,
                match_tier: None,
                status: FileStatus::Unmatched,
                has_live_video: false,
            },
        ])
        .unwrap();

        assert_eq!(db.get_total_media_count().unwrap(), 3);
    }

    #[test]
    fn test_pending_size_in_place_excludes_real_files() {
        let dir = tempdir().unwrap();
        let db = StateDatabase::open(&dir.path().join("size.db")).unwrap();
        let files = vec![
            MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("real.jpg"),
                },
                filename: "real.jpg".into(),
                extension: ".jpg".into(),
                size: 5_000,
            },
            MediaFileInsert {
                path: FilePath::Zip {
                    archive: PathBuf::from("takeout.zip"),
                    internal: "zip.jpg".into(),
                },
                filename: "zip.jpg".into(),
                extension: ".jpg".into(),
                size: 1_200,
            },
        ];
        db.insert_media_batch(&files).unwrap();
        let pending = db.load_pending_media_batch(None, 10).unwrap();
        db.apply_match_batch(&[
            MatchResult {
                id: pending[0].id,
                json_path: None,
                match_confidence: Some(100),
                match_tier: Some(1),
                status: FileStatus::Matched,
                has_live_video: false,
            },
            MatchResult {
                id: pending[1].id,
                json_path: None,
                match_confidence: Some(100),
                match_tier: Some(1),
                status: FileStatus::Matched,
                has_live_video: false,
            },
        ])
        .unwrap();

        assert_eq!(db.get_total_pending_size_for_mode(false).unwrap(), 6_200);
        assert_eq!(db.get_total_pending_size_for_mode(true).unwrap(), 1_200);
    }

    #[test]
    fn test_recover_interrupted_zero_confidence_match_stays_matched_low_confidence() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("recover_zero_conf.db");
        let file_id;
        {
            let db = StateDatabase::open(&db_path).unwrap();
            db.insert_media_batch(&[MediaFileInsert {
                path: FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("fuzzy.jpg"),
                },
                filename: "fuzzy.jpg".into(),
                extension: ".jpg".into(),
                size: 100,
            }])
            .unwrap();
            let pending = db.load_pending_media_batch(None, 10).unwrap();
            file_id = pending[0].id;
            db.apply_match_batch(&[MatchResult {
                id: file_id,
                json_path: Some(FilePath::Real {
                    base_components: 0,
                    abs: PathBuf::from("fuzzy.json"),
                }),
                match_confidence: Some(0),
                match_tier: Some(7),
                status: FileStatus::MatchedLowConfidence,
                has_live_video: false,
            }])
            .unwrap();
            assert!(db.try_mark_processing(file_id).unwrap());
        }

        let reopened = StateDatabase::open(&db_path).unwrap();
        let ready = reopened.load_ready_media_batch(None, 10).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].status, FileStatus::MatchedLowConfidence);
    }
}

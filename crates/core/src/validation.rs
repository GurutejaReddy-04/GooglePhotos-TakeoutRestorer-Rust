use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Queries `(available_bytes, total_bytes)` for the volume containing `path`
/// without triggering full-system drive enumeration on Windows.
pub fn query_disk_space(path: &Path) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut target = path.to_path_buf();
        while !target.exists() {
            if !target.pop() {
                break;
            }
        }
        let wide_path: Vec<u16> = target
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_bytes_available: u64 = 0;
        let mut total_bytes: u64 = 0;
        let ret = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide_path.as_ptr(),
                &mut free_bytes_available as *mut u64,
                &mut total_bytes as *mut u64,
                std::ptr::null_mut(),
            )
        };
        if ret != 0 {
            Some((free_bytes_available, total_bytes))
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        use sysinfo::Disks;
        let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let disks = Disks::new_with_refreshed_list();
        let mut best_match: Option<&sysinfo::Disk> = None;
        let mut best_len = 0;
        for disk in &disks {
            let mount_point = disk.mount_point();
            if resolved.starts_with(mount_point) {
                let len = mount_point.as_os_str().len();
                if len > best_len {
                    best_len = len;
                    best_match = Some(disk);
                }
            }
        }
        best_match.map(|d| (d.available_space(), d.total_space()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ValidationCode {
    Ok,
    OverlapsWithSource,
    DestInsideSource,
    SourceInsideDest,
    ReadOnly,
    InvalidPath,
    UnknownError,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum DestinationValidationKind {
    Valid,
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DestinationValidationResult {
    pub path: PathBuf,
    pub kind: DestinationValidationKind,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub code: ValidationCode,
    pub message: String,
}

pub fn validate_destination(dest: &Path, inputs: &[PathBuf]) -> DestinationValidationResult {
    let mut result = DestinationValidationResult {
        path: dest.to_path_buf(),
        kind: DestinationValidationKind::Valid,
        free_bytes: 0,
        total_bytes: 0,
        code: ValidationCode::Ok,
        message: String::new(),
    };

    if !dest.exists() {
        if let Err(e) = fs::create_dir_all(dest) {
            result.kind = DestinationValidationKind::Error;
            result.code = ValidationCode::InvalidPath;
            result.message = format!("Cannot create folder: {}", e);
            return result;
        }
    }

    let test_file = dest.join(".takeout_fixer_write_test");
    if let Err(e) = fs::File::create(&test_file) {
        result.kind = DestinationValidationKind::Error;
        result.code = ValidationCode::ReadOnly;
        result.message = format!("Cannot write to this folder: {}", e);
        return result;
    }
    let _ = fs::remove_file(test_file);

    if let Some((free_bytes, total_bytes)) = query_disk_space(dest) {
        result.free_bytes = free_bytes;
        result.total_bytes = total_bytes;
    }

    let dest_resolved = fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf());

    for inp in inputs {
        let inp_resolved = fs::canonicalize(inp).unwrap_or_else(|_| inp.to_path_buf());
        if dest_resolved == inp_resolved {
            result.kind = DestinationValidationKind::Warning;
            result.code = ValidationCode::OverlapsWithSource;
            result.message =
                "Destination is the same as a source folder. In-place mode will modify originals."
                    .to_string();
            return result;
        }

        if dest_resolved.starts_with(&inp_resolved) {
            result.kind = DestinationValidationKind::Warning;
            result.code = ValidationCode::DestInsideSource;
            result.message =
                "Destination is inside a source folder. This may cause issues in copy mode."
                    .to_string();
            return result;
        }

        if inp_resolved.starts_with(&dest_resolved) {
            result.kind = DestinationValidationKind::Warning;
            result.code = ValidationCode::SourceInsideDest;
            result.message =
                "A source folder is inside the destination. Output may mix with source files."
                    .to_string();
            return result;
        }
    }

    result
}

/// Validates whether in-place mode is safe given the input files.
/// Returns a warning message if any input is a ZIP archive and the output mode is InPlace,
/// since ZIP contents cannot be modified in-place.
pub fn validate_inplace_zip(inputs: &[PathBuf]) -> Option<String> {
    let has_zip = inputs.iter().any(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("zip"))
            .unwrap_or(false)
    });

    if has_zip {
        Some(
            "ZIP archives cannot be modified in-place. \
             Files will be extracted and copied to the output directory instead."
                .to_string(),
        )
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_query_disk_space_returns_positive_capacity() {
        let dir = tempdir().unwrap();
        if let Some((free, total)) = query_disk_space(dir.path()) {
            assert!(total >= free);
            assert!(total > 0);
        }
    }
}

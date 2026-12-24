//! Logical storage constants, run modes, and path layout resolution.

use std::fs;
use std::path::{Path, PathBuf};

use nianova_ext_sdk::{NianovaError, Result, StorageBucket, validate_namespaced_id};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

/// Organization directory segment used in installed mode.
pub const APP_ORG_NAME: &str = "nookloom";

/// Product directory segment used in installed mode.
pub const APP_PRODUCT_ID: &str = "nianova";

/// Data directory name created next to the executable in portable mode.
pub const PORTABLE_DATA_DIR_NAME: &str = "nianova-data";

/// Marker filenames next to the executable that activate portable mode.
pub const PORTABLE_MARKER_FILES: &[&str] = &["portable", ".portable"];

/// Frozen storage run mode selected once at application startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RunMode {
    Installed,
    Portable,
    Custom,
}

impl RunMode {
    /// Human-readable Chinese label for diagnostics and the About page.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Installed => "安装模式",
            Self::Portable => "便携模式",
            Self::Custom => "自定义模式",
        }
    }
}

/// Process storage scope distinguishing user-level apps from machine services.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StorageScope {
    User,
    Machine,
}

/// Resolved logical directory layout anchored at an injected storage root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppDataPaths {
    pub mode: RunMode,
    pub scope: StorageScope,
    pub root: PathBuf,
}

impl AppDataPaths {
    /// Returns the directory path for a top-level logical storage bucket.
    pub fn bucket_dir(&self, bucket: StorageBucket) -> PathBuf {
        let segment = match bucket {
            StorageBucket::Config => "config",
            StorageBucket::Data => "data",
            StorageBucket::Cache => "cache",
            StorageBucket::Logs => "logs",
            StorageBucket::Temp => "temp",
        };
        self.root.join(segment)
    }

    /// Returns the sandboxed directory for `ext_id` under `<root>/extensions/<ext_id>`.
    pub fn extension_dir(&self, ext_id: &str) -> Result<PathBuf> {
        validate_namespaced_id(ext_id)?;
        Ok(self.root.join("extensions").join(ext_id))
    }

    /// Returns the SQLite database path under `<data>/nianova.db`.
    pub fn db_path(&self) -> PathBuf {
        self.bucket_dir(StorageBucket::Data).join("nianova.db")
    }

    /// Creates all logical bucket directories and `extensions/`, then verifies
    /// write access using a temporary probe file inside `temp/`.
    ///
    /// In [`RunMode::Portable`], failures return an explicit error naming the
    /// portable directory instead of falling back to a system directory.
    pub fn ensure_dirs(&self) -> Result<()> {
        let dirs = [
            self.bucket_dir(StorageBucket::Config),
            self.bucket_dir(StorageBucket::Data),
            self.bucket_dir(StorageBucket::Cache),
            self.bucket_dir(StorageBucket::Logs),
            self.bucket_dir(StorageBucket::Temp),
            self.root.join("extensions"),
        ];

        for dir in &dirs {
            fs::create_dir_all(dir).map_err(|err| self.dir_error("create", dir, err))?;
        }

        let temp_dir = self.bucket_dir(StorageBucket::Temp);
        let probe = NamedTempFile::new_in(&temp_dir)
            .map_err(|err| self.dir_error("write probe in", &temp_dir, err))?;
        probe
            .close()
            .map_err(|err| self.dir_error("clean up probe in", &temp_dir, err))?;
        Ok(())
    }

    fn dir_error(&self, action: &str, dir: &Path, err: std::io::Error) -> NianovaError {
        if self.mode == RunMode::Portable {
            NianovaError::Storage(format!(
                "portable data directory {:?} is not writable (failed to {action} {:?}): {err}",
                self.root, dir
            ))
        } else {
            NianovaError::Storage(format!(
                "failed to {action} storage directory {:?}: {err}",
                dir
            ))
        }
    }
}

/// Resolves the storage root and [`RunMode`] using injected directories.
///
/// Priority:
/// 1. `custom_dir` -> [`RunMode::Custom`]
/// 2. `scope == User` and a portable marker file or `nianova-data` dir exists in `exe_dir`
///    -> [`RunMode::Portable`] at `<exe_dir>/nianova-data` (errors if `nianova-data` exists
///    as a non-directory without a marker file)
/// 3. `installed_base_dir` -> [`RunMode::Installed`] at `<base>/nookloom/nianova`
pub fn resolve_app_data_paths(
    exe_dir: &Path,
    custom_dir: Option<&Path>,
    installed_base_dir: Option<&Path>,
    scope: StorageScope,
) -> Result<AppDataPaths> {
    if let Some(dir) = custom_dir {
        if dir.as_os_str().is_empty() {
            return Err(NianovaError::InvalidInput(
                "custom data directory cannot be empty".into(),
            ));
        }
        return Ok(AppDataPaths {
            mode: RunMode::Custom,
            scope,
            root: dir.to_path_buf(),
        });
    }

    if scope == StorageScope::User {
        let has_marker = PORTABLE_MARKER_FILES
            .iter()
            .any(|marker| exe_dir.join(marker).exists());
        let portable_dir = exe_dir.join(PORTABLE_DATA_DIR_NAME);
        if has_marker || portable_dir.is_dir() {
            return Ok(AppDataPaths {
                mode: RunMode::Portable,
                scope,
                root: portable_dir,
            });
        }
        if portable_dir.exists() || portable_dir.is_symlink() {
            return Err(NianovaError::Storage(format!(
                "portable data path {:?} exists but is not a directory",
                portable_dir
            )));
        }
    }

    let base_dir = installed_base_dir.ok_or_else(|| {
        NianovaError::Storage("installed base data directory is unavailable".into())
    })?;
    if base_dir.as_os_str().is_empty() {
        return Err(NianovaError::InvalidInput(
            "installed base data directory cannot be empty".into(),
        ));
    }

    Ok(AppDataPaths {
        mode: RunMode::Installed,
        scope,
        root: base_dir.join(APP_ORG_NAME).join(APP_PRODUCT_ID),
    })
}

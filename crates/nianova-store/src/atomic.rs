//! Atomic filesystem write helper using same-directory temporary files.

use std::fs;
use std::io::Write;
use std::path::Path;

use nianova_ext_sdk::{NianovaError, Result};
use tempfile::NamedTempFile;

/// Writes `bytes` to `path` atomically by creating a temporary file in the same
/// directory, flushing, calling `sync_all`, and persisting over `path`.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.file_name().is_none() {
        return Err(NianovaError::InvalidInput(format!(
            "target path has no file name: {path:?}"
        )));
    }

    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => {
            fs::create_dir_all(dir)?;
            dir
        }
        _ => Path::new("."),
    };

    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .map_err(|err| NianovaError::Io(err.error))?;
    Ok(())
}

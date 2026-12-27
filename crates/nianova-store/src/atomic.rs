//! Atomic filesystem write helper using same-directory temporary files.

use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;

use nianova_ext_sdk::{NianovaError, Result};
use tempfile::NamedTempFile;

fn ensure_parent_dir(path: &Path) -> Result<&Path> {
    if path.file_name().is_none() {
        return Err(NianovaError::InvalidInput(format!(
            "target path has no file name: {path:?}"
        )));
    }

    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => {
            fs::create_dir_all(dir)?;
            Ok(dir)
        }
        _ => Ok(Path::new(".")),
    }
}

/// Writes `bytes` to `path` atomically by creating a temporary file in the same
/// directory, flushing, calling `sync_all`, and persisting over `path`.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = ensure_parent_dir(path)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .map_err(|err| NianovaError::Io(err.error))?;
    Ok(())
}

/// Streams content into a temporary file in the same directory as `path`.
///
/// When `write_fn` returns `Ok(true)`, the buffered writer is flushed, synced to
/// disk, and atomically persisted over `path`. When it returns `Ok(false)` or
/// `Err`, the temporary file is discarded and any existing file at `path` is left
/// untouched.
pub fn write_atomic_stream(
    path: &Path,
    write_fn: &mut dyn FnMut(&mut dyn Write) -> Result<bool>,
) -> Result<bool> {
    let parent = ensure_parent_dir(path)?;
    let tmp = NamedTempFile::new_in(parent)?;
    let mut writer = BufWriter::with_capacity(64 * 1024, tmp);

    match write_fn(&mut writer) {
        Ok(true) => {
            writer.flush()?;
            let tmp = writer
                .into_inner()
                .map_err(|err| NianovaError::Io(err.into_error()))?;
            tmp.as_file().sync_all()?;
            tmp.persist(path)
                .map_err(|err| NianovaError::Io(err.error))?;
            Ok(true)
        }
        Ok(false) => Ok(false),
        Err(err) => Err(err),
    }
}

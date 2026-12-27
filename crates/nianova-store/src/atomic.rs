//! Atomic filesystem write helper using same-directory temporary files.

use std::fs::{self, File};
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use nianova_ext_sdk::{NianovaError, Result};
use tempfile::NamedTempFile;

struct AbortableFile<'a> {
    file: &'a mut File,
    aborted: bool,
}

impl Write for AbortableFile<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.aborted {
            return Ok(buf.len());
        }
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.aborted {
            return Ok(());
        }
        self.file.flush()
    }
}

/// Closes the temporary file handle before removing its directory entry and
/// retries briefly on transient sharing violations (e.g. antivirus scanners).
fn discard_temp_file(tmp: NamedTempFile) {
    let path = tmp.path().to_path_buf();
    let temp_path = tmp.into_temp_path();
    match temp_path.close() {
        Ok(()) => return,
        Err(err) if err.kind() == ErrorKind::NotFound => return,
        Err(_) => {}
    }

    let deadline = Instant::now() + Duration::from_millis(100);
    let mut backoff = Duration::from_millis(2);
    for _ in 0..10 {
        match fs::remove_file(&path) {
            Ok(()) => return,
            Err(err) if err.kind() == ErrorKind::NotFound => return,
            Err(_) => {}
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(backoff.min(remaining));
        backoff = (backoff * 2).min(Duration::from_millis(20));
    }
}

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
    let write_result = (|| -> io::Result<()> {
        tmp.write_all(bytes)?;
        tmp.flush()?;
        tmp.as_file().sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        discard_temp_file(tmp);
        return Err(NianovaError::Io(err));
    }
    match tmp.persist(path) {
        Ok(_) => Ok(()),
        Err(err) => {
            let error = err.error;
            discard_temp_file(err.file);
            Err(NianovaError::Io(error))
        }
    }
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
    let mut tmp = NamedTempFile::new_in(parent)?;
    let mut writer = BufWriter::with_capacity(
        64 * 1024,
        AbortableFile {
            file: tmp.as_file_mut(),
            aborted: false,
        },
    );

    match write_fn(&mut writer) {
        Ok(true) => {
            let flush_result = writer.flush();
            drop(writer);
            if let Err(err) = flush_result {
                discard_temp_file(tmp);
                return Err(NianovaError::Io(err));
            }
            if let Err(err) = tmp.as_file().sync_all() {
                discard_temp_file(tmp);
                return Err(NianovaError::Io(err));
            }
            match tmp.persist(path) {
                Ok(_) => Ok(true),
                Err(err) => {
                    let error = err.error;
                    discard_temp_file(err.file);
                    Err(NianovaError::Io(error))
                }
            }
        }
        Ok(false) => {
            writer.get_mut().aborted = true;
            drop(writer);
            discard_temp_file(tmp);
            Ok(false)
        }
        Err(err) => {
            writer.get_mut().aborted = true;
            drop(writer);
            discard_temp_file(tmp);
            Err(err)
        }
    }
}

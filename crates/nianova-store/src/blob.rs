//! Filesystem-backed binary blob store with namespace and key boundary checks.

use std::fs;
use std::io::{self, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use nianova_ext_sdk::{
    BlobRef, NianovaError, Result, StorageBucket, validate_namespaced_id, validate_safe_segment,
};

use crate::atomic::{write_atomic, write_atomic_stream};

/// Binary blob storage scoped to a single logical bucket and namespace.
pub trait BlobStore: Send + Sync {
    fn put(&self, key: &str, bytes: &[u8]) -> Result<BlobRef>;
    fn get(&self, blob: &BlobRef) -> Result<Option<Vec<u8>>>;
    fn delete(&self, blob: &BlobRef) -> Result<()>;
    fn clear(&self) -> Result<u64>;

    /// Streams bytes produced by `write_fn` under `key`. Returning `Ok(None)`
    /// from this method mirrors `write_fn` returning `Ok(false)` (no blob committed).
    fn put_streaming(
        &self,
        key: &str,
        write_fn: &mut dyn FnMut(&mut dyn Write) -> Result<bool>,
    ) -> Result<Option<BlobRef>> {
        let mut buf = Vec::new();
        if write_fn(&mut buf)? {
            self.put(key, &buf).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Opens a streaming reader for `blob`, returning `Ok(None)` when it is absent.
    fn open_read(&self, blob: &BlobRef) -> Result<Option<Box<dyn std::io::Read + Send>>> {
        Ok(self
            .get(blob)?
            .map(|bytes| Box::new(std::io::Cursor::new(bytes)) as Box<dyn std::io::Read + Send>))
    }
}

/// Filesystem implementation of [`BlobStore`] backed by atomic writes.
pub struct FsBlobStore {
    root_dir: PathBuf,
    bucket: StorageBucket,
    namespace: String,
}

impl FsBlobStore {
    /// Creates a blob store rooted at `<bucket_dir>/<namespace>`.
    pub fn new(bucket_dir: &Path, bucket: StorageBucket, namespace: &str) -> Result<Self> {
        validate_namespaced_id(namespace)?;
        Ok(Self {
            root_dir: bucket_dir.join(namespace),
            bucket,
            namespace: namespace.to_string(),
        })
    }

    pub(crate) fn new_scoped(
        root_dir: PathBuf,
        bucket: StorageBucket,
        namespace: &str,
    ) -> Result<Self> {
        validate_namespaced_id(namespace)?;
        Ok(Self {
            root_dir,
            bucket,
            namespace: namespace.to_string(),
        })
    }

    fn resolve_ref(&self, blob: &BlobRef) -> Result<PathBuf> {
        if blob.bucket != self.bucket || blob.namespace != self.namespace {
            return Err(NianovaError::PermissionDenied(format!(
                "blob ref {:?}/{} does not belong to store {:?}/{}",
                blob.bucket, blob.namespace, self.bucket, self.namespace
            )));
        }
        validate_safe_segment(&blob.key)?;
        Ok(self.root_dir.join(&blob.key))
    }
}

impl BlobStore for FsBlobStore {
    fn put(&self, key: &str, bytes: &[u8]) -> Result<BlobRef> {
        validate_safe_segment(key)?;
        let path = self.root_dir.join(key);
        write_atomic(&path, bytes)?;
        Ok(BlobRef {
            bucket: self.bucket,
            namespace: self.namespace.clone(),
            key: key.to_string(),
        })
    }

    fn get(&self, blob: &BlobRef) -> Result<Option<Vec<u8>>> {
        let path = self.resolve_ref(blob)?;
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(NianovaError::Io(err)),
        }
    }

    fn delete(&self, blob: &BlobRef) -> Result<()> {
        let path = self.resolve_ref(blob)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(NianovaError::Io(err)),
        }
    }

    fn clear(&self) -> Result<u64> {
        clear_dir_contents(&self.root_dir)
    }

    fn put_streaming(
        &self,
        key: &str,
        write_fn: &mut dyn FnMut(&mut dyn Write) -> Result<bool>,
    ) -> Result<Option<BlobRef>> {
        validate_safe_segment(key)?;
        let path = self.root_dir.join(key);
        if write_atomic_stream(&path, write_fn)? {
            Ok(Some(BlobRef {
                bucket: self.bucket,
                namespace: self.namespace.clone(),
                key: key.to_string(),
            }))
        } else {
            Ok(None)
        }
    }

    fn open_read(&self, blob: &BlobRef) -> Result<Option<Box<dyn std::io::Read + Send>>> {
        let path = self.resolve_ref(blob)?;
        match fs::File::open(&path) {
            Ok(file) => Ok(Some(Box::new(BufReader::with_capacity(64 * 1024, file)))),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(NianovaError::Io(err)),
        }
    }
}

/// Removes all files and subdirectories inside `dir` without deleting `dir`
/// itself or following symlinks. Returns the total reclaimed byte count.
pub(crate) fn clear_dir_contents(dir: &Path) -> Result<u64> {
    let entries = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(NianovaError::Io(err)),
    };

    let mut reclaimed = 0u64;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            remove_symlink(&path, file_type)?;
        } else if file_type.is_dir() {
            reclaimed = reclaimed.saturating_add(clear_dir_contents(&path)?);
            remove_dir_with_retry(&path)?;
        } else {
            let len = fs::symlink_metadata(&path).map(|m| m.len()).unwrap_or(0);
            remove_file_with_retry(&path)?;
            reclaimed = reclaimed.saturating_add(len);
        }
    }
    Ok(reclaimed)
}

fn is_transient_windows_delete_error(err: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_DIR_NOT_EMPTY (145):
    // typical while another handle still has a file/directory in delete-pending state.
    matches!(err.raw_os_error(), Some(5 | 32 | 145))
}

const REMOVE_RETRY_BACKOFF_MS: [u64; 5] = [10, 20, 40, 80, 100];

fn remove_file_with_retry(path: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err)
                if is_transient_windows_delete_error(&err)
                    && attempt < REMOVE_RETRY_BACKOFF_MS.len() =>
            {
                thread::sleep(Duration::from_millis(REMOVE_RETRY_BACKOFF_MS[attempt]));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn remove_dir_with_retry(path: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::remove_dir(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err)
                if is_transient_windows_delete_error(&err)
                    && attempt < REMOVE_RETRY_BACKOFF_MS.len() =>
            {
                thread::sleep(Duration::from_millis(REMOVE_RETRY_BACKOFF_MS[attempt]));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn remove_symlink(path: &Path, file_type: fs::FileType) -> Result<()> {
    use std::os::windows::fs::FileTypeExt;
    if file_type.is_symlink_dir() {
        fs::remove_dir(path)?;
        return Ok(());
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        // Directory symlinks/junctions may require remove_dir to unlink without recursing.
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            fs::remove_dir(path).map_err(|_| NianovaError::Io(err))
        }
        Err(err) => Err(NianovaError::Io(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn transient_windows_delete_error_matches_only_expected_codes() {
        for code in [5, 32, 145] {
            assert!(
                is_transient_windows_delete_error(&io::Error::from_raw_os_error(code)),
                "OS error {code} must be treated as transient"
            );
        }
        for code in [1, 2, 3, 267] {
            assert!(
                !is_transient_windows_delete_error(&io::Error::from_raw_os_error(code)),
                "OS error {code} must not be treated as transient"
            );
        }
        assert!(!is_transient_windows_delete_error(&io::Error::other(
            "non-os error"
        )));
    }

    #[test]
    fn clear_retries_transient_file_lock_and_removes_nested_dirs() {
        let tmp = TempDir::new().unwrap();
        let store = FsBlobStore::new(tmp.path(), StorageBucket::Cache, "official.clear").unwrap();
        store.put("root.bin", b"12345").unwrap();

        let nested = store.root_dir.join("thumbs").join("sub");
        fs::create_dir_all(&nested).unwrap();
        let locked_path = nested.join("locked.bin");
        fs::write(&locked_path, b"1234567890").unwrap();
        // Default std File::open on Windows omits FILE_SHARE_DELETE, causing transient
        // ERROR_SHARING_VIOLATION (32) until the handle is closed after 45ms.
        let held = fs::File::open(&locked_path).unwrap();
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(45));
            drop(held);
        });

        let reclaimed = store
            .clear()
            .expect("clear must outlast transient delete lock");
        releaser.join().unwrap();

        assert_eq!(reclaimed, 15);
        assert!(
            store.root_dir.is_dir(),
            "store root itself must be preserved"
        );
        assert_eq!(fs::read_dir(&store.root_dir).unwrap().count(), 0);
        assert_eq!(store.clear().unwrap(), 0);
    }
}

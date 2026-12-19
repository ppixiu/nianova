//! Filesystem-backed binary blob store with namespace and key boundary checks.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use nianlai_ext_sdk::{
    BlobRef, NianlaiError, Result, StorageBucket, validate_namespaced_id, validate_safe_segment,
};

use crate::atomic::write_atomic;

/// Binary blob storage scoped to a single logical bucket and namespace.
pub trait BlobStore: Send + Sync {
    fn put(&self, key: &str, bytes: &[u8]) -> Result<BlobRef>;
    fn get(&self, blob: &BlobRef) -> Result<Option<Vec<u8>>>;
    fn delete(&self, blob: &BlobRef) -> Result<()>;
    fn clear(&self) -> Result<u64>;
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
            return Err(NianlaiError::PermissionDenied(format!(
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
            Err(err) => Err(NianlaiError::Io(err)),
        }
    }

    fn delete(&self, blob: &BlobRef) -> Result<()> {
        let path = self.resolve_ref(blob)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(NianlaiError::Io(err)),
        }
    }

    fn clear(&self) -> Result<u64> {
        clear_dir_contents(&self.root_dir)
    }
}

/// Removes all files and subdirectories inside `dir` without deleting `dir`
/// itself or following symlinks. Returns the total reclaimed byte count.
pub(crate) fn clear_dir_contents(dir: &Path) -> Result<u64> {
    let entries = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(NianlaiError::Io(err)),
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
            fs::remove_dir(&path)?;
        } else {
            let len = fs::symlink_metadata(&path).map(|m| m.len()).unwrap_or(0);
            fs::remove_file(&path)?;
            reclaimed = reclaimed.saturating_add(len);
        }
    }
    Ok(reclaimed)
}

#[cfg(windows)]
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
            fs::remove_dir(path).map_err(|_| NianlaiError::Io(err))
        }
        Err(err) => Err(NianlaiError::Io(err)),
    }
}

#[cfg(not(windows))]
fn remove_symlink(path: &Path, _file_type: fs::FileType) -> Result<()> {
    fs::remove_file(path)?;
    Ok(())
}

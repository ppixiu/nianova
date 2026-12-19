//! JSON file-backed key-value storage with atomic persistence.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nianlai_ext_sdk::{NianlaiError, Result, validate_namespaced_id};
use parking_lot::Mutex;
use serde_json::Value;

use crate::atomic::write_atomic;

/// Logical key-value store for JSON configuration values.
pub trait KeyValueStore: Send + Sync {
    fn get_json(&self, key: &str) -> Result<Option<Value>>;
    fn set_json(&self, key: &str, value: Value) -> Result<()>;
    fn remove(&self, key: &str) -> Result<()>;
}

struct FileKvInner {
    path: PathBuf,
    entries: Mutex<BTreeMap<String, Value>>,
}

/// JSON file-backed [`KeyValueStore`] stored at `<config>/<namespace>.json`.
///
/// Cloning shares the same in-memory map and lock so callers within one
/// `AppStorage` instance never overwrite each other's updates.
#[derive(Clone)]
pub struct FileKeyValueStore {
    inner: Arc<FileKvInner>,
}

impl FileKeyValueStore {
    /// Opens (or prepares to lazily create) `<config_dir>/<namespace>.json`.
    pub fn open(config_dir: &Path, namespace: &str) -> Result<Self> {
        validate_namespaced_id(namespace)?;
        let path = config_dir.join(format!("{namespace}.json"));
        let entries = load_entries(&path)?;
        Ok(Self {
            inner: Arc::new(FileKvInner {
                path,
                entries: Mutex::new(entries),
            }),
        })
    }

    fn persist(path: &Path, entries: &BTreeMap<String, Value>) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(entries).map_err(|err| {
            NianlaiError::Storage(format!("failed to serialize kv store {path:?}: {err}"))
        })?;
        write_atomic(path, &bytes)
    }
}

impl KeyValueStore for FileKeyValueStore {
    fn get_json(&self, key: &str) -> Result<Option<Value>> {
        validate_kv_key(key)?;
        Ok(self.inner.entries.lock().get(key).cloned())
    }

    fn set_json(&self, key: &str, value: Value) -> Result<()> {
        validate_kv_key(key)?;
        let mut entries = self.inner.entries.lock();
        let previous = entries.insert(key.to_string(), value);
        if let Err(err) = Self::persist(&self.inner.path, &entries) {
            match previous {
                Some(old) => {
                    entries.insert(key.to_string(), old);
                }
                None => {
                    entries.remove(key);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    fn remove(&self, key: &str) -> Result<()> {
        validate_kv_key(key)?;
        let mut entries = self.inner.entries.lock();
        let Some(previous) = entries.remove(key) else {
            return Ok(());
        };
        if let Err(err) = Self::persist(&self.inner.path, &entries) {
            entries.insert(key.to_string(), previous);
            return Err(err);
        }
        Ok(())
    }
}

fn validate_kv_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(NianlaiError::InvalidKey("kv key cannot be empty".into()));
    }
    Ok(())
}

fn load_entries(path: &Path) -> Result<BTreeMap<String, Value>> {
    let raw = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(NianlaiError::Io(err)),
    };
    let parsed: Value = serde_json::from_slice(&raw).map_err(|err| {
        NianlaiError::Storage(format!("failed to parse kv store {path:?}: {err}"))
    })?;
    let object = parsed.as_object().ok_or_else(|| {
        NianlaiError::Storage(format!("kv store {path:?} must contain a JSON object"))
    })?;
    Ok(object
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect())
}

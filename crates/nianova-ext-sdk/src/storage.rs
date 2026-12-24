//! Logical storage bucket types, blob references, and sandboxed extension storage trait.

use serde::{Deserialize, Serialize};

use crate::error::Result;

/// Storage buckets exposed to extensions for binary blobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExtBlobBucket {
    Data,
    Cache,
}

/// Application-wide logical storage buckets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StorageBucket {
    Config,
    Data,
    Cache,
    Logs,
    Temp,
}

/// Logical, portable reference to a stored binary blob (never stores absolute paths).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlobRef {
    pub bucket: StorageBucket,
    pub namespace: String,
    pub key: String,
}

/// Sandboxed persistence API exposed to an extension via [`crate::ExtensionHost`].
pub trait ExtensionStorage: Send + Sync {
    fn get_setting_json(&self, key: &str) -> Result<Option<serde_json::Value>>;
    fn set_setting_json(&self, key: &str, value: serde_json::Value) -> Result<()>;
    fn remove_setting(&self, key: &str) -> Result<()>;
    fn put_blob(&self, bucket: ExtBlobBucket, key: &str, bytes: &[u8]) -> Result<BlobRef>;
    fn get_blob(&self, blob: &BlobRef) -> Result<Option<Vec<u8>>>;
    fn delete_blob(&self, blob: &BlobRef) -> Result<()>;
}

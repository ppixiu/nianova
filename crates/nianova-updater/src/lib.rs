//! UI-agnostic update checking, HTTPS + SHA-256 verification, download, and apply planning.

pub mod download;
pub mod manager;
pub mod manifest;
pub mod portable;
pub mod verify;

pub use download::{DownloadProgress, build_http_client, download_asset_verified, fetch_manifest};
pub use manager::{
    PendingUpdateApply, UpdateCallback, UpdateManager, UpdateRunMode, UpdateSnapshot, UpdateState,
    UpdateTargetContext, cleanup_stale_downloads,
};
pub use manifest::{
    ALLOWED_DOWNLOAD_HOSTS, DEFAULT_MANIFEST_URL, MANIFEST_SCHEMA_VERSION, MAX_MANIFEST_BYTES,
    MAX_UPDATE_ASSET_BYTES, STABLE_CHANNEL, UpdateAsset, UpdateAssets, UpdateCompatibility,
    UpdateManifest, classify_update, parse_and_validate_manifest, validate_asset_filename,
    validate_download_url, validate_release_url,
};
pub use portable::{
    ApplyPortableOutcome, MAX_PORTABLE_UNCOMPRESSED_BYTES, PORTABLE_UPDATE_ALLOWLIST,
    STAGING_DIR_NAME, apply_portable_staged, apply_portable_staged_with_mode,
    cleanup_portable_update_artifacts, extract_portable_zip_safely, validate_portable_rel_path,
};
pub use verify::{HttpsSha256Verifier, ManifestVerifier, hex_encode, is_valid_sha256_hex};

use thiserror::Error;

/// Errors returned by the update subsystem.
#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("无效的更新清单：{0}")]
    InvalidManifest(String),
    #[error("不安全的更新地址：{0}")]
    UnsafeUrl(String),
    #[error("网络请求失败：{0}")]
    Network(String),
    #[error("下载校验失败：{0}")]
    Integrity(String),
    #[error("下载已取消")]
    Cancelled,
    #[error("更新包解压失败：{0}")]
    Archive(String),
    #[error("更新应用失败：{0}")]
    Apply(String),
    #[error("文件读写失败：{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, UpdateError>;

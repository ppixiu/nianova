//! Secure streaming downloader with official-domain allowlists, SHA-256 verification,
//! dual-source fallback, cancellation, and zip-slip-safe ONNX Runtime extraction.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use futures_util::StreamExt as _;
use reqwest::{Client, redirect};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::OcrStorageDirs;
use crate::registry::{ArtifactSpec, ModelSpec, RuntimeSpec};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REDIRECTS: usize = 8;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const MAX_RUNTIME_DLL_BYTES: u64 = 512 * 1024 * 1024;
const RUNTIME_DLL_NAME: &str = "onnxruntime.dll";
const RUNTIME_PROVIDERS_SHARED_NAME: &str = "onnxruntime_providers_shared.dll";
const RUNTIME_MANIFEST_FILE: &str = "runtime-manifest.json";
const MODEL_MANIFEST_FILE: &str = "manifest.json";

static NEXT_STAGING_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Errors produced by the OCR downloader and archive extractor.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("下载已取消")]
    Cancelled,
    #[error("不安全的下载地址：{0}")]
    UnsafeUrl(String),
    #[error("网络请求失败：{0}")]
    Network(String),
    #[error("下载校验失败：{0}")]
    Integrity(String),
    #[error("运行时压缩包解压失败：{0}")]
    Archive(String),
    #[error("文件读写失败：{0}")]
    Io(#[from] io::Error),
}

pub type DownloadResult<T> = std::result::Result<T, DownloadError>;

impl From<DownloadError> for nianova_ext_sdk::NianovaError {
    fn from(err: DownloadError) -> Self {
        match err {
            DownloadError::Io(e) => nianova_ext_sdk::NianovaError::Io(e),
            DownloadError::UnsafeUrl(msg) | DownloadError::Integrity(msg) => {
                nianova_ext_sdk::NianovaError::InvalidInput(msg)
            }
            other => nianova_ext_sdk::NianovaError::Platform(other.to_string()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ManifestFileEntry {
    pub path: String,
    pub size: u64,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeManifest {
    pub version: String,
    #[serde(default)]
    pub archive_sha256: String,
    pub files: Vec<ManifestFileEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelManifest {
    pub version: u32,
    #[serde(default)]
    pub engine_id: String,
    pub files: Vec<ManifestFileEntry>,
}

/// Returns hex-encoded lowercase digest string.
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Official domains allowed for OCR model/runtime downloads and redirects.
pub fn is_allowed_download_host(host: &str) -> bool {
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    matches!(
        host.as_str(),
        "objects.githubusercontent.com" | "release-assets.githubusercontent.com"
    ) || [
        "modelscope.cn",
        "aliyuncs.com",
        "huggingface.co",
        "hf.co",
        "github.com",
    ]
    .iter()
    .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

fn is_loopback_host(host: &str) -> bool {
    let clean = host.trim_start_matches('[').trim_end_matches(']');
    if clean.eq_ignore_ascii_case("localhost") {
        return true;
    }
    clean
        .parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Validates an OCR download URL: HTTPS + official host allowlist by default.
/// Loopback HTTP is permitted only when `allow_loopback_http` is explicitly enabled.
pub fn validate_download_url(raw: &str, allow_loopback_http: bool) -> DownloadResult<reqwest::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(DownloadError::UnsafeUrl("URL 为空或包含控制字符".into()));
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| DownloadError::UnsafeUrl(format!("URL 格式无效：{e}")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(DownloadError::UnsafeUrl("URL 不允许包含认证信息".into()));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| DownloadError::UnsafeUrl("URL 缺少主机名".into()))?
        .to_ascii_lowercase();

    if allow_loopback_http && is_loopback_host(&host) && parsed.scheme() == "http" {
        return Ok(parsed);
    }
    if parsed.scheme() != "https" {
        return Err(DownloadError::UnsafeUrl(format!(
            "仅允许 HTTPS 下载：{trimmed}"
        )));
    }
    if parsed.port().is_some_and(|port| port != 443) {
        return Err(DownloadError::UnsafeUrl(format!(
            "不允许非标准 HTTPS 端口：{trimmed}"
        )));
    }
    if !is_allowed_download_host(&host) {
        return Err(DownloadError::UnsafeUrl(format!(
            "不允许的下载域名：{host}"
        )));
    }
    Ok(parsed)
}

/// Builds a `reqwest::Client` enforcing the URL allowlist on every redirect hop.
pub fn build_http_client(allow_loopback_http: bool) -> DownloadResult<Client> {
    let policy = redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error(io::Error::other("too many redirects"));
        }
        let target = attempt.url().as_str().to_owned();
        match validate_download_url(&target, allow_loopback_http) {
            Ok(_) => attempt.follow(),
            Err(err) => attempt.error(io::Error::other(err.to_string())),
        }
    });
    Client::builder()
        .user_agent(concat!("Nianova-OCR/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .redirect(policy)
        .build()
        .map_err(|e| DownloadError::Network(format!("初始化 HTTP 客户端失败：{e}")))
}

/// Computes SHA-256 of a local file using bounded memory.
pub fn sha256_file(path: &Path) -> DownloadResult<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

/// Files of at least 8 KiB use `(len, modified)` fingerprint caching so repeated `list_engines()`
/// calls never re-read DLL / `.onnx` payloads on the UI thread. Smaller files (such as tiny
/// test-fixture DLLs) are hashed directly every time.
const DIGEST_CACHE_MIN_FILE_BYTES: u64 = 8 * 1024;
const DIGEST_CACHE_MAX_ENTRIES: usize = 512;

struct CachedFileDigest {
    len: u64,
    modified: SystemTime,
    sha256_lower: String,
}

static FILE_DIGEST_CACHE: OnceLock<StdMutex<HashMap<PathBuf, CachedFileDigest>>> = OnceLock::new();

fn file_digest_cache() -> &'static StdMutex<HashMap<PathBuf, CachedFileDigest>> {
    FILE_DIGEST_CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn verify_file_digest(
    path: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> DownloadResult<bool> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(_) => return Ok(false),
    };
    if !meta.is_file() || meta.len() != expected_size {
        return Ok(false);
    }

    if expected_size < DIGEST_CACHE_MIN_FILE_BYTES {
        let actual = sha256_file(path)?;
        return Ok(actual.eq_ignore_ascii_case(expected_sha256));
    }

    let Some(modified) = meta.modified().ok() else {
        let actual = sha256_file(path)?;
        return Ok(actual.eq_ignore_ascii_case(expected_sha256));
    };
    let cache = file_digest_cache();
    let cached_match = cache.lock().ok().and_then(|guard| {
        guard.get(path).and_then(|entry| {
            if entry.len == expected_size && entry.modified == modified {
                Some(entry.sha256_lower.eq_ignore_ascii_case(expected_sha256))
            } else {
                None
            }
        })
    });
    if let Some(hit) = cached_match {
        return Ok(hit);
    }

    let actual = sha256_file(path)?;
    let matches_expected = actual.eq_ignore_ascii_case(expected_sha256);
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= DIGEST_CACHE_MAX_ENTRIES && !guard.contains_key(path) {
            guard.clear();
        }
        guard.insert(
            path.to_path_buf(),
            CachedFileDigest {
                len: expected_size,
                modified,
                sha256_lower: actual,
            },
        );
    }
    Ok(matches_expected)
}

/// Resolves the installation directory of the shared ONNX Runtime (`<runtime_root>/onnxruntime/<version>`).
pub fn runtime_install_dir(runtime_root: &Path, spec: &RuntimeSpec) -> PathBuf {
    spec.runtime_dir(runtime_root)
}

/// Full path to the shared `onnxruntime.dll` under `runtime_root`.
pub fn runtime_dll_path(runtime_root: &Path, spec: &RuntimeSpec) -> PathBuf {
    runtime_install_dir(runtime_root, spec).join(RUNTIME_DLL_NAME)
}

/// Fast on-disk readiness check (never loads DLLs or ONNX models): manifest + required files exist.
pub fn is_runtime_ready(runtime_root: &Path, spec: &RuntimeSpec) -> bool {
    let dir = runtime_install_dir(runtime_root, spec);
    dir.join(RUNTIME_MANIFEST_FILE).is_file()
        && dir
            .join(RUNTIME_DLL_NAME)
            .metadata()
            .map(|m| m.is_file())
            .unwrap_or(false)
}

struct CachedRuntimeManifest {
    len: u64,
    modified: SystemTime,
    manifest: Option<RuntimeManifest>,
}

static RUNTIME_MANIFEST_CACHE: OnceLock<StdMutex<HashMap<PathBuf, CachedRuntimeManifest>>> =
    OnceLock::new();

fn runtime_manifest_cache() -> &'static StdMutex<HashMap<PathBuf, CachedRuntimeManifest>> {
    RUNTIME_MANIFEST_CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn load_runtime_manifest_cached(manifest_path: &Path) -> Option<Option<RuntimeManifest>> {
    let meta = fs::metadata(manifest_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    let Some(modified) = meta.modified().ok() else {
        let raw = fs::read(manifest_path).ok()?;
        return Some(serde_json::from_slice::<RuntimeManifest>(&raw).ok());
    };

    let cache = runtime_manifest_cache();
    let cached = cache.lock().ok().and_then(|guard| {
        guard.get(manifest_path).and_then(|entry| {
            if entry.len == len && entry.modified == modified {
                Some(entry.manifest.clone())
            } else {
                None
            }
        })
    });
    if let Some(hit) = cached {
        return Some(hit);
    }

    let parsed = fs::read(manifest_path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<RuntimeManifest>(&raw).ok());
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 64 && !guard.contains_key(manifest_path) {
            guard.clear();
        }
        guard.insert(
            manifest_path.to_path_buf(),
            CachedRuntimeManifest {
                len,
                modified,
                manifest: parsed.clone(),
            },
        );
    }
    Some(parsed)
}

/// Verifies readiness plus recorded per-DLL hashes (when present in `runtime-manifest.json`).
pub fn verify_runtime_integrity(runtime_root: &Path, spec: &RuntimeSpec) -> bool {
    let dir = runtime_install_dir(runtime_root, spec);
    let manifest_path = dir.join(RUNTIME_MANIFEST_FILE);
    // Single stat of runtime-manifest.json (also serves as existence/readiness gate).
    let Some(parsed) = load_runtime_manifest_cached(&manifest_path) else {
        return false;
    };
    if let Some(manifest) = parsed {
        if manifest.files.is_empty() {
            // Hand-crafted manifest with empty `files`: still require an installed onnxruntime.dll.
            return dir
                .join(RUNTIME_DLL_NAME)
                .metadata()
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false);
        }
        for entry in &manifest.files {
            if entry.path.contains("..") || entry.path.contains('/') || entry.path.contains('\\') {
                return false;
            }
            let file_path = dir.join(&entry.path);
            if entry.sha256.is_empty() {
                if !file_path.is_file() {
                    return false;
                }
            } else if !matches!(
                verify_file_digest(&file_path, entry.size, &entry.sha256),
                Ok(true)
            ) {
                return false;
            }
        }
        return true;
    }
    // Hand-crafted manifest without structured file entries: still require a non-empty DLL.
    dir.join(RUNTIME_DLL_NAME)
        .metadata()
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// Checks whether a local model directory has `manifest.json` and all required model files on disk.
pub fn is_model_installed(model_dir: &Path, spec: &ModelSpec) -> bool {
    if !model_dir.join(MODEL_MANIFEST_FILE).is_file() {
        return false;
    }
    spec.required_paths()
        .iter()
        .all(|rel| safe_join_relative(model_dir, rel).is_some_and(|p| p.is_file()))
}

fn safe_join_relative(root: &Path, rel: &str) -> Option<PathBuf> {
    let normalized = rel.replace('\\', "/");
    if normalized.starts_with('/') || normalized.contains(':') {
        return None;
    }
    let mut out = root.to_path_buf();
    for comp in normalized.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            return None;
        }
        out.push(comp);
    }
    Some(out)
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> DownloadResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| DownloadError::Archive(format!("序列化清单失败：{e}")))?;
    let tmp_name = format!(
        "{}.tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("manifest.json"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    let write_res = (|| -> DownloadResult<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(&bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Asynchronously interruptible cancellation signal backed by an `AtomicBool` and `tokio::sync::Notify`.
#[derive(Debug)]
pub struct CancelSignal {
    flag: AtomicBool,
    notify: tokio::sync::Notify,
}

impl CancelSignal {
    pub fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    /// Sets the cancellation flag and wakes all tasks awaiting cancellation.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Completes immediately if already cancelled, otherwise waits until `cancel()` is called.
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

impl Default for CancelSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// Borrowed cancellation source supporting both `CancelSignal` (Notify-driven) and plain `&AtomicBool`
/// (polled on short async intervals so `stream.next()` / `send()` awaits are still interruptible).
pub(crate) enum CancelRef<'a> {
    Signal(&'a CancelSignal),
    Atomic(&'a AtomicBool),
}

impl CancelRef<'_> {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Signal(s) => s.is_cancelled(),
            Self::Atomic(flag) => flag.load(Ordering::Relaxed),
        }
    }

    async fn cancelled(&self) {
        match self {
            Self::Signal(s) => s.cancelled().await,
            Self::Atomic(flag) => {
                while !flag.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)] // download context params kept explicit for job callers
async fn download_single_url(
    client: &Client,
    raw_url: &str,
    part_path: &Path,
    expected_size: u64,
    expected_sha256: &str,
    allow_loopback_http: bool,
    cancel: &CancelRef<'_>,
    on_file_progress: &dyn Fn(u64),
) -> DownloadResult<()> {
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    if expected_size == 0 || expected_sha256.is_empty() {
        return Err(DownloadError::Integrity(
            "产物缺少预期大小或 SHA-256".into(),
        ));
    }
    let url = validate_download_url(raw_url, allow_loopback_http)?;
    if let Some(parent) = part_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::remove_file(part_path);

    let send_fut = client.get(url).send();
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(DownloadError::Cancelled);
        }
        res = send_fut => res.map_err(|e| DownloadError::Network(format!("请求下载失败：{e}")))?,
    };
    if cancel.is_cancelled() {
        drop(resp);
        return Err(DownloadError::Cancelled);
    }
    if !resp.status().is_success() {
        return Err(DownloadError::Network(format!(
            "服务器返回异常状态码：{}",
            resp.status()
        )));
    }
    if let Some(len) = resp.content_length()
        && len != expected_size
    {
        return Err(DownloadError::Integrity(format!(
            "远程文件大小（{len}）与预期不一致（{expected_size}）"
        )));
    }

    let mut file = File::create(part_path)?;
    let result: DownloadResult<()> = async {
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;
        let mut last_report = Instant::now() - PROGRESS_INTERVAL;
        let mut stream = resp.bytes_stream();
        loop {
            let next_item = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(DownloadError::Cancelled);
                }
                item = stream.next() => item,
            };
            let Some(chunk_res) = next_item else {
                break;
            };
            if cancel.is_cancelled() {
                return Err(DownloadError::Cancelled);
            }
            let chunk =
                chunk_res.map_err(|e| DownloadError::Network(format!("读取下载流失败：{e}")))?;
            let next = downloaded.saturating_add(chunk.len() as u64);
            if next > expected_size {
                return Err(DownloadError::Integrity(
                    "下载字节数超过清单声明大小".into(),
                ));
            }
            file.write_all(&chunk)?;
            hasher.update(&chunk);
            downloaded = next;
            if last_report.elapsed() >= PROGRESS_INTERVAL {
                last_report = Instant::now();
                on_file_progress(downloaded);
            }
        }
        if cancel.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        if downloaded != expected_size {
            return Err(DownloadError::Integrity(format!(
                "文件下载不完整（已下载 {downloaded}，期望 {expected_size}）"
            )));
        }
        file.flush()?;
        file.sync_all()?;
        let actual_sha = hex_encode(&hasher.finalize());
        if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
            return Err(DownloadError::Integrity(format!(
                "SHA-256 校验失败：期望 {expected_sha256}，实际 {actual_sha}"
            )));
        }
        on_file_progress(downloaded);
        Ok(())
    }
    .await;

    drop(file);
    if let Err(err) = result {
        let _ = fs::remove_file(part_path);
        return Err(err);
    }
    Ok(())
}

/// Downloads one artifact into `dest_dir/<relative_path>` (via `.part` file) with URL fallback.
/// Every mirror failure (network, non-2xx, size mismatch, SHA-256 mismatch) falls back to the next URL;
/// cancellation aborts immediately (interrupting pending HTTP requests/reads), removes `.part` files,
/// and never falls back to another mirror after cancellation.
pub async fn download_artifact_with_fallback(
    client: &Client,
    artifact: &ArtifactSpec,
    dest_dir: &Path,
    allow_loopback_http: bool,
    cancel: &AtomicBool,
    on_file_progress: &dyn Fn(u64),
) -> DownloadResult<PathBuf> {
    download_artifact_with_cancel(
        client,
        artifact,
        dest_dir,
        allow_loopback_http,
        &CancelRef::Atomic(cancel),
        on_file_progress,
    )
    .await
}

async fn download_artifact_with_cancel(
    client: &Client,
    artifact: &ArtifactSpec,
    dest_dir: &Path,
    allow_loopback_http: bool,
    cancel: &CancelRef<'_>,
    on_file_progress: &dyn Fn(u64),
) -> DownloadResult<PathBuf> {
    let final_path = safe_join_relative(dest_dir, artifact.relative_path).ok_or_else(|| {
        DownloadError::Integrity(format!("非法产物相对路径：{}", artifact.relative_path))
    })?;
    let mut part_os = final_path.as_os_str().to_os_string();
    part_os.push(".part");
    let part_path = PathBuf::from(part_os);
    fs::create_dir_all(dest_dir)?;

    let mut last_err: Option<DownloadError> = None;
    if artifact.urls.is_empty() {
        return Err(DownloadError::Network("产物没有配置下载地址".into()));
    }

    for url in artifact.urls {
        if cancel.is_cancelled() {
            let _ = fs::remove_file(&part_path);
            return Err(DownloadError::Cancelled);
        }
        let _ = fs::remove_file(&part_path);
        match download_single_url(
            client,
            url,
            &part_path,
            artifact.expected_size,
            artifact.sha256,
            allow_loopback_http,
            cancel,
            on_file_progress,
        )
        .await
        {
            Ok(()) => {
                if cancel.is_cancelled() {
                    let _ = fs::remove_file(&part_path);
                    return Err(DownloadError::Cancelled);
                }
                if let Some(parent) = final_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                if let Err(err) = replace_file(&part_path, &final_path) {
                    let _ = fs::remove_file(&part_path);
                    return Err(err.into());
                }
                return Ok(final_path);
            }
            Err(DownloadError::Cancelled) => {
                let _ = fs::remove_file(&part_path);
                return Err(DownloadError::Cancelled);
            }
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                tracing::debug!(url = %url, path = %artifact.relative_path, error = %err, "OCR artifact mirror failed");
                last_err = Some(err);
            }
        }
    }

    let _ = fs::remove_file(&part_path);
    Err(last_err.unwrap_or_else(|| DownloadError::Network("所有下载源均失败".into())))
}

fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if to.exists() {
                fs::remove_file(to)?;
                return fs::rename(from, to);
            }
            // Cross-volume fallback: copy then remove source.
            let _ = first_err;
            fs::copy(from, to)?;
            let _ = fs::remove_file(from);
            Ok(())
        }
    }
}

/// Safely extracts `lib/onnxruntime.dll` (and `lib/onnxruntime_providers_shared.dll` when present)
/// from the runtime zip into `staging_dir`, rejecting any zip-slip entries and writing `runtime-manifest.json`.
pub fn extract_runtime_zip(
    zip_path: &Path,
    staging_dir: &Path,
    spec: &RuntimeSpec,
) -> DownloadResult<RuntimeManifest> {
    fs::create_dir_all(staging_dir)?;
    let file = File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| DownloadError::Archive(format!("无法读取 zip：{e}")))?;

    let mut files: Vec<ManifestFileEntry> = Vec::new();
    let mut has_main_dll = false;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| DownloadError::Archive(format!("读取 zip 条目失败：{e}")))?;
        let raw_name = entry.name().to_owned();
        let normalized = raw_name.replace('\\', "/");
        let is_absolute = normalized.starts_with('/') || raw_name.starts_with('\\');
        let has_drive = normalized
            .split('/')
            .any(|seg| seg.contains(':') || seg == "..");
        if is_absolute || has_drive || entry.enclosed_name().is_none() {
            return Err(DownloadError::Archive(format!(
                "压缩包包含不安全路径（zip-slip）：{raw_name}"
            )));
        }
        if entry.is_dir() {
            continue;
        }
        let comps: Vec<&str> = normalized
            .split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .collect();
        let is_dll = comps.len() >= 2
            && comps[comps.len() - 2] == "lib"
            && (comps[comps.len() - 1] == RUNTIME_DLL_NAME
                || comps[comps.len() - 1] == RUNTIME_PROVIDERS_SHARED_NAME);
        if !is_dll {
            continue;
        }
        let target_name = comps[comps.len() - 1];
        if target_name == RUNTIME_DLL_NAME && has_main_dll {
            continue;
        }

        let out_path = staging_dir.join(target_name);
        let mut out_file = File::create(&out_path)?;
        let mut limited = (&mut entry).take(MAX_RUNTIME_DLL_BYTES.saturating_add(1));
        let copied = io::copy(&mut limited, &mut out_file)?;
        out_file.flush()?;
        out_file.sync_all()?;
        drop(out_file);
        if copied == 0 || copied > MAX_RUNTIME_DLL_BYTES {
            let _ = fs::remove_file(&out_path);
            return Err(DownloadError::Archive(format!(
                "{target_name} 解压大小异常（{copied} 字节）"
            )));
        }

        let sha256 = sha256_file(&out_path)?;
        if target_name == RUNTIME_DLL_NAME {
            has_main_dll = true;
        }
        files.retain(|f| f.path != target_name);
        files.push(ManifestFileEntry {
            path: target_name.to_owned(),
            size: copied,
            sha256,
        });
    }

    if !has_main_dll {
        return Err(DownloadError::Archive(
            "压缩包 lib/ 目录中缺少 onnxruntime.dll".into(),
        ));
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = RuntimeManifest {
        version: spec.version.to_owned(),
        archive_sha256: spec.sha256.to_owned(),
        files,
    };
    write_json_atomic(&staging_dir.join(RUNTIME_MANIFEST_FILE), &manifest)?;
    Ok(manifest)
}

fn copy_dir_recursive(src: &Path, dst: &Path, manifest_names: &[&str]) -> DownloadResult<()> {
    fs::create_dir_all(dst)?;
    let mut deferred = Vec::new();
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy().into_owned();
        if manifest_names.contains(&name_str.as_str()) {
            deferred.push((path, dst.join(&name)));
            continue;
        }
        let out = dst.join(&name);
        if path.is_dir() {
            copy_dir_recursive(&path, &out, manifest_names)?;
        } else if path.is_file() {
            fs::copy(&path, &out)?;
        }
    }
    // Write manifests last so readers only observe fully committed installations.
    for (from, to) in deferred {
        write_file_bytes_atomic_from(&from, &to)?;
    }
    Ok(())
}

fn write_file_bytes_atomic_from(from: &Path, to: &Path) -> DownloadResult<()> {
    let bytes = fs::read(from)?;
    let tmp = to.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, to)?;
    Ok(())
}

/// Commits a verified staging directory into `target_dir`, replacing any previous install atomically
/// where possible (manifest committed last on fallback copy).
pub fn commit_staging_dir(staging: &Path, target: &Path) -> DownloadResult<()> {
    let parent = target
        .parent()
        .ok_or_else(|| DownloadError::Archive("目标目录缺少父目录".into()))?;
    fs::create_dir_all(parent)?;

    if !target.exists() {
        match fs::rename(staging, target) {
            Ok(()) => return Ok(()),
            Err(_) => {
                // Cross-device link (staging in temp_dir, target elsewhere) or permission issue:
                // fall back to staged copy below.
            }
        }
    }

    let stamp = NEXT_STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    let backup = parent.join(format!(
        ".ocr-old-{}-{stamp}",
        target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("model")
    ));
    let had_old = target.exists();
    if had_old && fs::rename(target, &backup).is_err() {
        let meta = fs::symlink_metadata(target)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            fs::remove_dir_all(target)?;
        } else {
            fs::remove_file(target)?;
        }
    }

    let commit_res: DownloadResult<()> = (|| {
        if fs::rename(staging, target).is_ok() {
            return Ok(());
        }
        if target.exists() {
            let _ = fs::remove_dir_all(target);
        }
        copy_dir_recursive(
            staging,
            target,
            &[MODEL_MANIFEST_FILE, RUNTIME_MANIFEST_FILE],
        )?;
        Ok(())
    })();

    if commit_res.is_err() {
        let _ = fs::remove_dir_all(target);
        if had_old && backup.exists() {
            let _ = fs::rename(&backup, target);
        }
        return commit_res;
    }

    if backup.exists() {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

struct TempJobDir(PathBuf);

impl Drop for TempJobDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Orchestrates a full local model + shared runtime download job (blocking-safe inside tokio `block_on`).
///
/// Downloads happen strictly serially into `dirs.temp_dir/<job_id>/`, checking `cancel` in real time.
/// Only after every file passes exact size + SHA-256 verification are files committed to their final
/// runtime/model directories with atomic manifest markers. Temporary directories and `.part` files
/// are removed on success, failure, and cancellation.
fn is_artifact_already_verified(model_dir: &Path, artifact: &ArtifactSpec) -> bool {
    safe_join_relative(model_dir, artifact.relative_path).is_some_and(|p| {
        verify_file_digest(&p, artifact.expected_size, artifact.sha256).unwrap_or(false)
    })
}

/// Computes exact bytes still needing network download (runtime if integrity check fails plus any
/// model artifacts not already verified on disk). Shared by status/skip logic and download progress.
pub(crate) fn compute_missing_download_bytes(
    dirs: &OcrStorageDirs,
    model: &ModelSpec,
    runtime: &RuntimeSpec,
) -> u64 {
    let runtime_ready = verify_runtime_integrity(&dirs.runtime_dir, runtime);
    compute_missing_download_bytes_with_runtime(dirs, model, runtime, runtime_ready)
}

/// Same as [`compute_missing_download_bytes`], reusing an already-computed runtime integrity result.
pub(crate) fn compute_missing_download_bytes_with_runtime(
    dirs: &OcrStorageDirs,
    model: &ModelSpec,
    runtime: &RuntimeSpec,
    runtime_ready: bool,
) -> u64 {
    let runtime_missing_bytes = if runtime_ready {
        0
    } else {
        runtime.estimated_bytes
    };
    let model_dir = dirs.models_dir.join(model.id);
    // Short-circuit missing model directories with one stat instead of probing manifest + files.
    let model_missing_bytes = if !model_dir.is_dir() || model.files.is_empty() {
        model.estimated_bytes
    } else {
        model.files.iter().fold(0u64, |acc, artifact| {
            if is_artifact_already_verified(&model_dir, artifact) {
                acc
            } else {
                acc.saturating_add(artifact.expected_size)
            }
        })
    };
    runtime_missing_bytes.saturating_add(model_missing_bytes)
}

#[allow(clippy::too_many_arguments)] // public job entry point; keep parameter list stable
pub async fn run_model_download_job(
    client: &Client,
    dirs: &OcrStorageDirs,
    model: &ModelSpec,
    runtime: &RuntimeSpec,
    job_id: &str,
    allow_loopback_http: bool,
    cancel: &AtomicBool,
    on_progress: &(dyn Fn(u64, u64) + Sync),
) -> DownloadResult<()> {
    run_model_download_job_inner(
        client,
        dirs,
        model,
        runtime,
        job_id,
        allow_loopback_http,
        &CancelRef::Atomic(cancel),
        on_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)] // mirrors run_model_download_job with CancelSignal
pub(crate) async fn run_model_download_job_signal(
    client: &Client,
    dirs: &OcrStorageDirs,
    model: &ModelSpec,
    runtime: &RuntimeSpec,
    job_id: &str,
    allow_loopback_http: bool,
    cancel: &CancelSignal,
    on_progress: &(dyn Fn(u64, u64) + Sync),
) -> DownloadResult<()> {
    run_model_download_job_inner(
        client,
        dirs,
        model,
        runtime,
        job_id,
        allow_loopback_http,
        &CancelRef::Signal(cancel),
        on_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)] // shared inner implementation of the job entry points
async fn run_model_download_job_inner(
    client: &Client,
    dirs: &OcrStorageDirs,
    model: &ModelSpec,
    runtime: &RuntimeSpec,
    job_id: &str,
    allow_loopback_http: bool,
    cancel: &CancelRef<'_>,
    on_progress: &(dyn Fn(u64, u64) + Sync),
) -> DownloadResult<()> {
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }

    // Inspect actual missing parts (runtime integrity + per-artifact verification on disk) before
    // any network request, then emit initial progress with the exact real total download volume.
    let need_runtime = !verify_runtime_integrity(&dirs.runtime_dir, runtime);
    let target_model_dir = dirs.models_dir.join(model.id);
    let already_verified: Vec<bool> = model
        .files
        .iter()
        .map(|artifact| is_artifact_already_verified(&target_model_dir, artifact))
        .collect();
    let model_bytes_total = if model.files.is_empty() {
        model.estimated_bytes
    } else {
        model
            .files
            .iter()
            .zip(already_verified.iter())
            .filter(|(_, verified)| !**verified)
            .map(|(artifact, _)| artifact.expected_size)
            .sum()
    };
    let total_bytes = model_bytes_total.saturating_add(if need_runtime {
        runtime.estimated_bytes
    } else {
        0
    });

    // Emit (0, total_bytes) immediately so Downloading status reflects true total right away.
    on_progress(0, total_bytes);

    let job_dir = dirs.temp_dir.join(job_id);
    let _ = fs::remove_dir_all(&job_dir);
    fs::create_dir_all(&job_dir)?;
    let _guard = TempJobDir(job_dir.clone());

    let mut completed = 0u64;
    let emit = |completed_now: u64| {
        on_progress(completed_now.min(total_bytes), total_bytes);
    };

    if need_runtime {
        let archive = runtime.archive_spec();
        let runtime_part_dir = job_dir.join("runtime");
        let zip_staging = runtime_part_dir.join("archive");
        let zip_path = download_artifact_with_cancel(
            client,
            &archive,
            &zip_staging,
            allow_loopback_http,
            cancel,
            &|file_done| {
                let cur = completed.saturating_add(file_done);
                emit(cur);
            },
        )
        .await?;

        if cancel.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }

        let runtime_staging = job_dir.join("runtime-staging");
        extract_runtime_zip(&zip_path, &runtime_staging, runtime)?;
        commit_staging_dir(
            &runtime_staging,
            &runtime_install_dir(&dirs.runtime_dir, runtime),
        )?;
        completed = completed.saturating_add(runtime.estimated_bytes);
        emit(completed);
    }

    let model_staging = job_dir.join("model-staging");
    fs::create_dir_all(&model_staging)?;
    let mut manifest_files = Vec::new();

    for (idx, artifact) in model.files.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        if already_verified.get(idx).copied().unwrap_or(false) {
            // Already verified on disk: reuse locally (e.g. runtime-only repair) without re-downloading.
            if let (Some(src), Some(dst)) = (
                safe_join_relative(&target_model_dir, artifact.relative_path),
                safe_join_relative(&model_staging, artifact.relative_path),
            ) {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&src, &dst)?;
            }
            tracing::debug!(path = %artifact.relative_path, "reusing verified local model artifact");
        } else {
            download_artifact_with_cancel(
                client,
                artifact,
                &model_staging,
                allow_loopback_http,
                cancel,
                &|file_done| {
                    let cur = completed.saturating_add(file_done);
                    emit(cur);
                },
            )
            .await?;
            completed = completed.saturating_add(artifact.expected_size);
            emit(completed);
        }
        manifest_files.push(ManifestFileEntry {
            path: artifact.relative_path.to_owned(),
            size: artifact.expected_size,
            sha256: artifact.sha256.to_ascii_lowercase(),
        });
    }

    let manifest = ModelManifest {
        version: 1,
        engine_id: model.id.to_owned(),
        files: manifest_files,
    };
    write_json_atomic(&model_staging.join(MODEL_MANIFEST_FILE), &manifest)?;

    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    commit_staging_dir(&model_staging, &target_model_dir)?;
    emit(total_bytes);
    Ok(())
}

/// Synchronous convenience wrapper running [`run_model_download_job`] on a single-thread tokio runtime.
pub fn run_model_download_job_blocking(
    dirs: &OcrStorageDirs,
    model: &ModelSpec,
    runtime: &RuntimeSpec,
    job_id: &str,
    allow_loopback_http: bool,
    cancel: &AtomicBool,
    on_progress: &(dyn Fn(u64, u64) + Sync),
) -> DownloadResult<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| DownloadError::Network(format!("初始化下载运行时失败：{e}")))?;
    let client = build_http_client(allow_loopback_http)?;
    rt.block_on(run_model_download_job(
        &client,
        dirs,
        model,
        runtime,
        job_id,
        allow_loopback_http,
        cancel,
        on_progress,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_download_url_official_allowlist_and_rejections() {
        let loopback_urls = [
            "http://127.0.0.1:12345/x",
            "http://localhost:12345/x",
            "http://[::1]:12345/x",
        ];
        // (allow_loopback_http, expected_ok, cases)
        let table: [(bool, bool, &[&str]); 5] = [
            (
                false,
                true,
                &[
                    "https://modelscope.cn/models/PaddlePaddle/x/resolve/master/inference.onnx",
                    "https://www.modelscope.cn/models/x",
                    "https://MODELSCOPE.CN./models/x",
                    "https://huggingface.co/PaddlePaddle/x/resolve/abc/inference.onnx",
                    "https://cdn-lfs.huggingface.co/repos/ab/cd",
                    "https://hf.co/x/resolve/main/y",
                    "https://github.com/microsoft/onnxruntime/releases/download/v1.24.4/a.zip",
                    "https://objects.githubusercontent.com/github-production-release-asset/a",
                    "https://release-assets.githubusercontent.com/github-production-release-asset/a",
                    "https://modelscope.oss-cn-beijing.aliyuncs.com/models/a.zip",
                    "https://modelscope.cn:443/a",
                ],
            ),
            (
                false,
                false,
                &[
                    "http://modelscope.cn/models/x",
                    "http://127.0.0.1:8080/x",
                    "http://localhost:8080/x",
                    "https://127.0.0.1/x",
                    "https://evil.example.com/x",
                    "https://modelscope.cn.evil.com/x",
                    "https://fakehuggingface.co/x",
                    "https://modelscope.cn:8443/x",
                    "https://user:pass@modelscope.cn/x",
                    "https://user@modelscope.cn/x",
                    "ftp://modelscope.cn/x",
                    "file:///C:/models/x",
                    "data:application/octet-stream;base64,AAAA",
                    "",
                    "   ",
                    "https://modelscope.cn/a\r\nX-Evil: 1",
                    "not a url",
                ],
            ),
            // Loopback HTTP opt-in opens loopback HTTP only, and only when explicitly enabled.
            (true, true, &loopback_urls),
            (false, false, &loopback_urls),
            (
                true,
                false,
                &[
                    "http://192.0.2.10/x",
                    "http://modelscope.cn/x",
                    "http://user:pass@127.0.0.1:1234/x",
                    "https://evil.example.com/x",
                ],
            ),
        ];
        for (allow_loopback, expected_ok, urls) in table {
            for u in urls {
                let res = validate_download_url(u, allow_loopback);
                assert_eq!(
                    res.is_ok(),
                    expected_ok,
                    "validate_download_url({u:?}, {allow_loopback}) mismatch: {res:?}"
                );
            }
        }
    }

    #[test]
    fn manifest_paths_stay_inside_model_directory() {
        let root = Path::new("model");
        assert_eq!(
            safe_join_relative(root, r"det\inference.onnx"),
            Some(root.join("det").join("inference.onnx"))
        );
        for path in [
            r"..\outside",
            "det/../../outside",
            r"C:\outside",
            "/outside",
        ] {
            assert_eq!(safe_join_relative(root, path), None, "{path}");
        }
    }
}

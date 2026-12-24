//! Streaming HTTPS client with strict redirect allowlisting and SHA-256 verification.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use reqwest::{Client, redirect};
use sha2::{Digest, Sha256};

use crate::manifest::{
    ALLOWED_DOWNLOAD_HOSTS, MAX_MANIFEST_BYTES, MAX_UPDATE_ASSET_BYTES, UpdateAsset,
    UpdateManifest, parse_and_validate_manifest_inner, validate_url_with_hosts,
};
use crate::verify::{ManifestVerifier, hex_encode};
use crate::{Result, UpdateError};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REDIRECTS: usize = 8;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Progress snapshot emitted during asset downloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: u64,
}

/// Builds a `reqwest::Client` enforcing HTTPS and [`ALLOWED_DOWNLOAD_HOSTS`] on every redirect.
pub fn build_http_client(user_agent: &str) -> Result<Client> {
    build_http_client_inner(user_agent, false)
}

pub(crate) fn build_http_client_inner(
    user_agent: &str,
    allow_loopback_http: bool,
) -> Result<Client> {
    let policy = redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error(std::io::Error::other("too many redirects"));
        }
        let target = attempt.url().as_str();
        match validate_url_with_hosts(target, ALLOWED_DOWNLOAD_HOSTS, allow_loopback_http) {
            Ok(_) => attempt.follow(),
            Err(err) => attempt.error(std::io::Error::other(err.to_string())),
        }
    });

    Client::builder()
        .user_agent(user_agent)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .redirect(policy)
        .build()
        .map_err(|err| UpdateError::Network(format!("初始化 HTTP 客户端失败：{err}")))
}

/// Fetches, verifies, and parses `latest.json` within [`MAX_MANIFEST_BYTES`].
pub async fn fetch_manifest(
    client: &Client,
    url: &str,
    verifier: &dyn ManifestVerifier,
) -> Result<UpdateManifest> {
    fetch_manifest_inner(client, url, verifier, false).await
}

pub(crate) async fn fetch_manifest_inner(
    client: &Client,
    url: &str,
    verifier: &dyn ManifestVerifier,
    allow_loopback_http: bool,
) -> Result<UpdateManifest> {
    let validated = validate_url_with_hosts(url, ALLOWED_DOWNLOAD_HOSTS, allow_loopback_http)?;
    let resp = client
        .get(validated)
        .send()
        .await
        .map_err(|err| UpdateError::Network(format!("获取更新清单失败：{err}")))?;
    if !resp.status().is_success() {
        return Err(UpdateError::Network(format!(
            "服务器返回异常状态码：{}",
            resp.status()
        )));
    }
    if let Some(len) = resp.content_length()
        && len > MAX_MANIFEST_BYTES as u64
    {
        return Err(UpdateError::InvalidManifest(format!(
            "更新清单超过大小上限（{len} > {MAX_MANIFEST_BYTES}）"
        )));
    }

    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|err| UpdateError::Network(format!("读取更新清单失败：{err}")))?;
        if body.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
            return Err(UpdateError::InvalidManifest("更新清单超过大小上限".into()));
        }
        body.extend_from_slice(&chunk);
    }

    verifier.verify_manifest(&body)?;
    parse_and_validate_manifest_inner(&body, allow_loopback_http)
}

fn check_existing_verified(path: &Path, asset: &UpdateAsset) -> bool {
    use std::io::Read as _;
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != asset.size {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    let actual = hex_encode(&hasher.finalize());
    actual.eq_ignore_ascii_case(&asset.sha256)
}

/// Downloads `asset` into `dest_dir/<filename>` via a `.part` file, verifying exact size and SHA-256.
pub async fn download_asset_verified(
    client: &Client,
    asset: &UpdateAsset,
    dest_dir: &Path,
    cancel: &AtomicBool,
    on_progress: impl Fn(DownloadProgress),
) -> Result<PathBuf> {
    download_asset_verified_inner(client, asset, dest_dir, cancel, on_progress, false).await
}

pub(crate) async fn download_asset_verified_inner(
    client: &Client,
    asset: &UpdateAsset,
    dest_dir: &Path,
    cancel: &AtomicBool,
    on_progress: impl Fn(DownloadProgress),
    allow_loopback_http: bool,
) -> Result<PathBuf> {
    let url = validate_url_with_hosts(&asset.url, ALLOWED_DOWNLOAD_HOSTS, allow_loopback_http)?;
    if asset.size == 0 || asset.size > MAX_UPDATE_ASSET_BYTES {
        return Err(UpdateError::InvalidManifest(format!(
            "产物 {} 大小超出上限：{}",
            asset.filename, asset.size
        )));
    }
    fs::create_dir_all(dest_dir)?;

    let final_path = dest_dir.join(&asset.filename);
    if check_existing_verified(&final_path, asset) {
        on_progress(DownloadProgress {
            downloaded: asset.size,
            total: asset.size,
        });
        return Ok(final_path);
    }

    let part_path = dest_dir.join(format!("{}.part", asset.filename));
    let _ = fs::remove_file(&part_path);

    let cleanup_part = |path: &Path| {
        let _ = fs::remove_file(path);
    };

    if cancel.load(Ordering::Relaxed) {
        return Err(UpdateError::Cancelled);
    }

    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|err| UpdateError::Network(format!("连接下载服务器失败：{err}")))?;
    if !resp.status().is_success() {
        return Err(UpdateError::Network(format!(
            "下载服务器返回异常状态码：{}",
            resp.status()
        )));
    }
    if let Some(len) = resp.content_length()
        && len != asset.size
    {
        return Err(UpdateError::Integrity(format!(
            "远程文件大小（{len}）与清单不一致（{}）",
            asset.size
        )));
    }

    let mut file = File::create(&part_path)?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let mut last_report = Instant::now();
    let mut last_percent = 0u64;
    let mut stream = resp.bytes_stream();

    while let Some(chunk_res) = stream.next().await {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            cleanup_part(&part_path);
            return Err(UpdateError::Cancelled);
        }
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(err) => {
                drop(file);
                cleanup_part(&part_path);
                return Err(UpdateError::Network(format!("下载中断：{err}")));
            }
        };
        let next = downloaded.saturating_add(chunk.len() as u64);
        if next > MAX_UPDATE_ASSET_BYTES || next > asset.size {
            drop(file);
            cleanup_part(&part_path);
            return Err(UpdateError::Integrity("下载体积超过清单声明上限".into()));
        }
        if let Err(err) = file.write_all(&chunk) {
            drop(file);
            cleanup_part(&part_path);
            return Err(err.into());
        }
        hasher.update(&chunk);
        downloaded = next;

        let pct = (downloaded.saturating_mul(100)) / asset.size;
        if pct > last_percent || last_report.elapsed() >= PROGRESS_INTERVAL {
            last_percent = pct;
            last_report = Instant::now();
            on_progress(DownloadProgress {
                downloaded,
                total: asset.size,
            });
        }
    }

    if downloaded != asset.size {
        drop(file);
        cleanup_part(&part_path);
        return Err(UpdateError::Integrity(format!(
            "文件下载不完整（已下载 {downloaded}，期望 {}）",
            asset.size
        )));
    }

    file.flush()?;
    file.sync_all()?;
    drop(file);

    let actual_sha = hex_encode(&hasher.finalize());
    if !actual_sha.eq_ignore_ascii_case(&asset.sha256) {
        cleanup_part(&part_path);
        return Err(UpdateError::Integrity(format!(
            "SHA-256 校验失败：期望 {}，实际 {actual_sha}",
            asset.sha256
        )));
    }

    // Replace existing target atomically on Windows/POSIX.
    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&part_path, &final_path)?;
    on_progress(DownloadProgress {
        downloaded: asset.size,
        total: asset.size,
    });
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use tempfile::TempDir;

    fn serve_once(status: &str, body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_owned();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        format!("http://127.0.0.1:{}/asset.exe", addr.port())
    }

    fn sha256_of(bytes: &[u8]) -> String {
        hex_encode(&Sha256::digest(bytes))
    }

    #[test]
    fn download_verifies_sha256_and_cleans_part_on_mismatch_or_cancel() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = build_http_client_inner("NianovaTest/0.2.0", true).unwrap();
        let tmp = TempDir::new().unwrap();

        // Happy path
        let payload = b"hello-nianova-update-payload".to_vec();
        let ok_url = serve_once("200 OK", payload.clone());
        let ok_asset = UpdateAsset {
            filename: "nianova-0.3.0-x64-setup.exe".into(),
            url: ok_url,
            size: payload.len() as u64,
            sha256: sha256_of(&payload),
        };
        let cancel = AtomicBool::new(false);
        let seen = parking_lot::Mutex::new(Vec::new());
        let path = rt
            .block_on(download_asset_verified_inner(
                &client,
                &ok_asset,
                tmp.path(),
                &cancel,
                |p| seen.lock().push(p),
                true,
            ))
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), payload);
        assert!(!tmp.path().join("nianova-0.3.0-x64-setup.exe.part").exists());
        assert_eq!(seen.lock().last().unwrap().downloaded, payload.len() as u64);

        // SHA-256 mismatch cleans up .part
        let bad_url = serve_once("200 OK", b"tampered-bytes".to_vec());
        let bad_asset = UpdateAsset {
            filename: "bad.exe".into(),
            url: bad_url,
            size: b"tampered-bytes".len() as u64,
            sha256: "0".repeat(64),
        };
        let err = rt
            .block_on(download_asset_verified_inner(
                &client,
                &bad_asset,
                tmp.path(),
                &cancel,
                |_| {},
                true,
            ))
            .unwrap_err();
        assert!(matches!(err, UpdateError::Integrity(_)));
        assert!(!tmp.path().join("bad.exe").exists());
        assert!(!tmp.path().join("bad.exe.part").exists());

        // Pre-cancelled download returns Cancelled immediately
        let pre_cancel = AtomicBool::new(true);
        let cancelled = rt
            .block_on(download_asset_verified_inner(
                &client,
                &bad_asset,
                tmp.path(),
                &pre_cancel,
                |_| {},
                true,
            ))
            .unwrap_err();
        assert!(matches!(cancelled, UpdateError::Cancelled));
    }

    #[test]
    fn redirect_to_http_or_untrusted_host_is_blocked() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = build_http_client_inner("NianovaTest/0.2.0", false).unwrap();
        let cancel = AtomicBool::new(false);
        let tmp = TempDir::new().unwrap();
        let bad_asset = UpdateAsset {
            filename: "evil.exe".into(),
            url: "http://127.0.0.1:9/evil.exe".into(),
            size: 10,
            sha256: "a".repeat(64),
        };
        let err = rt
            .block_on(download_asset_verified(
                &client,
                &bad_asset,
                tmp.path(),
                &cancel,
                |_| {},
            ))
            .unwrap_err();
        assert!(matches!(err, UpdateError::UnsafeUrl(_)));
    }
}

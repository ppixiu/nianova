//! Update manifest schema, strict URL/filename validation, and compatibility checks.

use nianova_ext_sdk::{is_windows_reserved_name, validate_safe_segment};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::verify::is_valid_sha256_hex;
use crate::{Result, UpdateError};

/// Official GitHub Releases static update manifest endpoint (avoids REST API rate limits).
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/ppixiu/nianova/releases/latest/download/latest.json";

/// Strict HTTPS host allowlist while running in HTTPS + SHA-256 verification mode.
pub const ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Supported update manifest schema version.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Supported release channel in v1.
pub const STABLE_CHANNEL: &str = "stable";

/// Maximum accepted size of `latest.json` (1 MiB).
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// Maximum accepted size of a downloaded installer or portable archive (128 MiB).
pub const MAX_UPDATE_ASSET_BYTES: u64 = 128 * 1024 * 1024;

/// Machine-readable update manifest published alongside each GitHub Release.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub version: String,
    pub channel: String,
    pub pub_date: String,
    #[serde(default)]
    pub min_compatible_version: Option<String>,
    #[serde(default)]
    pub breaking_update: bool,
    #[serde(default)]
    pub breaking_reason: Option<String>,
    pub ipc_protocol_version: u16,
    pub release_url: String,
    #[serde(default)]
    pub notes_md: String,
    pub assets: UpdateAssets,
}

/// Platform release assets carried in [`UpdateManifest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAssets {
    pub windows_x64_setup: UpdateAsset,
    pub windows_x64_portable: UpdateAsset,
}

/// Metadata for a single downloadable release artifact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAsset {
    pub filename: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

/// Upgrade classification relative to the currently running application version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCompatibility {
    UpToDate,
    CompatibleUpgrade,
    IncompatibleUpgrade { reason: String },
    Downgrade,
}

fn parse_stable_semver(raw: &str) -> Option<Version> {
    let trimmed = raw.trim();
    let core = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let parsed = Version::parse(core).ok()?;
    if !parsed.pre.is_empty() || !parsed.build.is_empty() {
        return None;
    }
    Some(parsed)
}

/// Validates that `raw` is an HTTPS URL pointing at [`ALLOWED_DOWNLOAD_HOSTS`].
pub fn validate_download_url(raw: &str) -> Result<reqwest::Url> {
    validate_url_with_hosts(raw, ALLOWED_DOWNLOAD_HOSTS, false)
}

/// Validates that `release_url` is a safe HTTPS URL on `github.com`.
pub fn validate_release_url(raw: &str) -> Result<reqwest::Url> {
    validate_url_with_hosts(raw, &["github.com"], false)
}

pub(crate) fn validate_url_with_hosts(
    raw: &str,
    allowed_hosts: &[&str],
    allow_loopback_http: bool,
) -> Result<reqwest::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UpdateError::UnsafeUrl("URL 不能为空".into()));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(UpdateError::UnsafeUrl("URL 包含非法控制字符".into()));
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|err| UpdateError::UnsafeUrl(format!("URL 格式无效：{err}")))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(UpdateError::UnsafeUrl("URL 不允许内嵌认证信息".into()));
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| UpdateError::UnsafeUrl("URL 缺少主机名".into()))?
        .to_ascii_lowercase();

    if allow_loopback_http
        && parsed.scheme() == "http"
        && matches!(host.as_str(), "127.0.0.1" | "localhost")
    {
        return Ok(parsed);
    }

    if parsed.scheme() != "https" {
        return Err(UpdateError::UnsafeUrl(format!(
            "仅允许 HTTPS 地址：{trimmed}"
        )));
    }
    if parsed.port().is_some() && parsed.port() != Some(443) {
        return Err(UpdateError::UnsafeUrl(format!(
            "不允许非标准 HTTPS 端口：{trimmed}"
        )));
    }
    if !allowed_hosts
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        return Err(UpdateError::UnsafeUrl(format!("不允许的下载域名：{host}")));
    }
    Ok(parsed)
}

/// Validates an artifact filename and its expected lowercase file extension (e.g. `"exe"` or `"zip"`).
pub fn validate_asset_filename(name: &str, expected_ext: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed != name {
        return Err(UpdateError::InvalidManifest(format!(
            "产物文件名非法：{name:?}"
        )));
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains(':') {
        return Err(UpdateError::InvalidManifest(format!(
            "产物文件名不能包含路径分隔符或冒号：{name:?}"
        )));
    }
    if trimmed.ends_with('.') || trimmed.ends_with(' ') || is_windows_reserved_name(trimmed) {
        return Err(UpdateError::InvalidManifest(format!(
            "产物文件名不符合安全规则：{name:?}"
        )));
    }
    validate_safe_segment(trimmed)
        .map_err(|err| UpdateError::InvalidManifest(format!("产物文件名非法：{err}")))?;

    let ext = trimmed
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if ext != expected_ext.to_ascii_lowercase() {
        return Err(UpdateError::InvalidManifest(format!(
            "产物 {trimmed} 扩展名不匹配，期望 .{expected_ext}"
        )));
    }
    Ok(())
}

fn validate_asset(
    asset: &UpdateAsset,
    expected_ext: &str,
    allow_loopback_http: bool,
) -> Result<()> {
    validate_asset_filename(&asset.filename, expected_ext)?;
    validate_url_with_hosts(&asset.url, ALLOWED_DOWNLOAD_HOSTS, allow_loopback_http)?;
    if asset.size == 0 || asset.size > MAX_UPDATE_ASSET_BYTES {
        return Err(UpdateError::InvalidManifest(format!(
            "产物 {} 大小超出允许范围：{} 字节",
            asset.filename, asset.size
        )));
    }
    if !is_valid_sha256_hex(&asset.sha256) {
        return Err(UpdateError::InvalidManifest(format!(
            "产物 {} 的 SHA-256 摘要格式无效",
            asset.filename
        )));
    }
    Ok(())
}

/// Parses and strictly validates raw `latest.json` bytes.
pub fn parse_and_validate_manifest(raw: &[u8]) -> Result<UpdateManifest> {
    parse_and_validate_manifest_inner(raw, false)
}

pub(crate) fn parse_and_validate_manifest_inner(
    raw: &[u8],
    allow_loopback_http: bool,
) -> Result<UpdateManifest> {
    if raw.len() > MAX_MANIFEST_BYTES {
        return Err(UpdateError::InvalidManifest(format!(
            "更新清单超过大小上限（{MAX_MANIFEST_BYTES} 字节）"
        )));
    }
    let manifest: UpdateManifest = serde_json::from_slice(raw)
        .map_err(|err| UpdateError::InvalidManifest(format!("JSON 解析失败：{err}")))?;
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(UpdateError::InvalidManifest(format!(
            "不支持的清单格式版本：{}",
            manifest.schema_version
        )));
    }
    if manifest.channel != STABLE_CHANNEL {
        return Err(UpdateError::InvalidManifest(format!(
            "首期仅支持 stable 更新通道，收到：{}",
            manifest.channel
        )));
    }
    if parse_stable_semver(&manifest.version).is_none() {
        return Err(UpdateError::InvalidManifest(format!(
            "无效的稳定版版本号：{}",
            manifest.version
        )));
    }
    if let Some(min_ver) = manifest
        .min_compatible_version
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        && parse_stable_semver(min_ver).is_none()
    {
        return Err(UpdateError::InvalidManifest(format!(
            "无效的 min_compatible_version：{min_ver}"
        )));
    }
    validate_release_url(&manifest.release_url)?;
    validate_asset(
        &manifest.assets.windows_x64_setup,
        "exe",
        allow_loopback_http,
    )?;
    validate_asset(
        &manifest.assets.windows_x64_portable,
        "zip",
        allow_loopback_http,
    )?;
    Ok(manifest)
}

/// Classifies installing `manifest` over `current_version`.
pub fn classify_update(current_version: &str, manifest: &UpdateManifest) -> UpdateCompatibility {
    let Some(current) = parse_stable_semver(current_version) else {
        return UpdateCompatibility::IncompatibleUpgrade {
            reason: format!("当前版本号格式无法识别：{current_version}"),
        };
    };
    let Some(target) = parse_stable_semver(&manifest.version) else {
        return UpdateCompatibility::IncompatibleUpgrade {
            reason: format!("目标版本号格式无法识别：{}", manifest.version),
        };
    };
    if target == current {
        return UpdateCompatibility::UpToDate;
    }
    if target < current {
        return UpdateCompatibility::Downgrade;
    }
    if manifest.breaking_update {
        let reason = manifest
            .breaking_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "此版本包含破坏性更新，请先卸载旧版本再安装新版本".to_owned());
        return UpdateCompatibility::IncompatibleUpgrade { reason };
    }
    if let Some(min_raw) = manifest
        .min_compatible_version
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        && let Some(min_ver) = parse_stable_semver(min_raw)
        && current < min_ver
    {
        let reason = manifest
            .breaking_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|r| format!("{r}（最低兼容版本 v{min_ver}）"))
            .unwrap_or_else(|| format!("当前版本 v{current} 低于新版本最低兼容版本 v{min_ver}"));
        return UpdateCompatibility::IncompatibleUpgrade { reason };
    }
    if target.major != current.major {
        return UpdateCompatibility::IncompatibleUpgrade {
            reason: format!(
                "跨大版本更新（v{} → v{}），请通过安装向导确认",
                current.major, target.major
            ),
        };
    }
    UpdateCompatibility::CompatibleUpgrade
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest_json(version: &str, channel: &str, min_compat: Option<&str>) -> Vec<u8> {
        let sha = "a".repeat(64);
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "version": version,
            "channel": channel,
            "pub_date": "2026-12-24T12:00:00Z",
            "min_compatible_version": min_compat,
            "ipc_protocol_version": 5,
            "release_url": format!("https://github.com/ppixiu/nianova/releases/tag/v{version}"),
            "notes_md": "- 优化更新流程",
            "assets": {
                "windows_x64_setup": {
                    "filename": format!("nianova-{version}-x64-setup.exe"),
                    "url": format!("https://github.com/ppixiu/nianova/releases/download/v{version}/nianova-{version}-x64-setup.exe"),
                    "size": 1024,
                    "sha256": sha,
                },
                "windows_x64_portable": {
                    "filename": format!("nianova-{version}-x64-portable.zip"),
                    "url": format!("https://github.com/ppixiu/nianova/releases/download/v{version}/nianova-{version}-x64-portable.zip"),
                    "size": 512,
                    "sha256": sha,
                }
            }
        }))
        .unwrap()
    }

    #[test]
    fn manifest_validation_accepts_stable_and_rejects_unsafe_inputs() {
        let raw = sample_manifest_json("0.3.0", "stable", Some("0.1.0"));
        let manifest = parse_and_validate_manifest(&raw).unwrap();
        assert_eq!(manifest.version, "0.3.0");
        assert_eq!(manifest.ipc_protocol_version, 5);

        // Non-stable channel rejected
        assert!(parse_and_validate_manifest(&sample_manifest_json("0.3.0", "beta", None)).is_err());
        // Prerelease semver rejected
        assert!(
            parse_and_validate_manifest(&sample_manifest_json("0.3.0-beta.1", "stable", None))
                .is_err()
        );
        // Unsafe URLs rejected
        for bad in [
            "",
            "http://github.com/ppixiu/nianova/releases/latest/download/latest.json",
            "https://evil.example.com/setup.exe",
            "https://user:pass@github.com/ppixiu/nianova/setup.exe",
            "https://github.com:8443/ppixiu/nianova/setup.exe",
        ] {
            assert!(
                validate_download_url(bad).is_err(),
                "expected reject: {bad}"
            );
        }
        assert!(validate_download_url("https://objects.githubusercontent.com/foo/bar.exe").is_ok());
        assert!(
            validate_download_url("https://release-assets.githubusercontent.com/foo/bar.zip")
                .is_ok()
        );

        // Unsafe filenames rejected
        for bad in ["../a.exe", "sub/a.exe", "a.zip", "CON.exe", "a.exe "] {
            assert!(
                validate_asset_filename(bad, "exe").is_err(),
                "expected reject: {bad}"
            );
        }
        assert!(validate_asset_filename("nianova-0.3.0-x64-setup.exe", "exe").is_ok());
    }

    #[test]
    fn classify_update_handles_all_cases() {
        let m021 =
            parse_and_validate_manifest(&sample_manifest_json("0.2.1", "stable", None)).unwrap();
        assert_eq!(
            classify_update("0.2.1", &m021),
            UpdateCompatibility::UpToDate
        );
        assert_eq!(
            classify_update("0.2.0", &m021),
            UpdateCompatibility::CompatibleUpgrade
        );
        assert_eq!(
            classify_update("0.3.0", &m021),
            UpdateCompatibility::Downgrade
        );

        let m040_min =
            parse_and_validate_manifest(&sample_manifest_json("0.4.0", "stable", Some("0.3.0")))
                .unwrap();
        assert!(matches!(
            classify_update("0.2.0", &m040_min),
            UpdateCompatibility::IncompatibleUpgrade { .. }
        ));
        assert_eq!(
            classify_update("0.3.0", &m040_min),
            UpdateCompatibility::CompatibleUpgrade
        );

        let m100 =
            parse_and_validate_manifest(&sample_manifest_json("1.0.0", "stable", None)).unwrap();
        assert!(matches!(
            classify_update("0.9.0", &m100),
            UpdateCompatibility::IncompatibleUpgrade { .. }
        ));

        let mut breaking = m021.clone();
        breaking.breaking_update = true;
        breaking.breaking_reason = Some("存储结构调整，需先卸载旧版".into());
        assert_eq!(
            classify_update("0.2.0", &breaking),
            UpdateCompatibility::IncompatibleUpgrade {
                reason: "存储结构调整，需先卸载旧版".into()
            }
        );
        assert_eq!(
            classify_update("0.2.1", &breaking),
            UpdateCompatibility::UpToDate
        );
    }
}

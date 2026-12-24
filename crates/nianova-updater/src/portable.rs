//! Safe portable zip extraction, allowlisted rename-aside swap, rollback, and cleanup.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use nianova_ext_sdk::{is_windows_reserved_name, validate_safe_segment};
use nianova_platform::is_dir_writable;
use zip::ZipArchive;

use crate::{Result, UpdateError};

/// Only these relative files may ever be replaced during a portable self-update.
/// `portable`, `.portable`, and `nianova-data/` are strictly untouchable.
pub const PORTABLE_UPDATE_ALLOWLIST: &[&str] = &[
    "nianova-app.exe",
    "nianova-indexd.exe",
    "README.txt",
    "LICENSE",
];

/// Same-volume staging directory placed beside `nianova-app.exe` in portable mode.
pub const STAGING_DIR_NAME: &str = ".nianova-update-staging";

/// Maximum uncompressed total bytes accepted from a portable update zip (512 MiB).
pub const MAX_PORTABLE_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum uncompressed bytes accepted for any single file inside a portable zip (256 MiB).
const MAX_SINGLE_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Summary produced after applying staged portable files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyPortableOutcome {
    pub replaced_files: Vec<String>,
    pub skipped_locked_files: Vec<String>,
}

/// Validates a relative path from a zip archive and returns its normalized `/`-separated form.
pub fn validate_portable_rel_path(raw: &str) -> Result<String> {
    if raw.is_empty() {
        return Err(UpdateError::Archive("压缩包路径为空".into()));
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(UpdateError::Archive(format!("拒绝绝对路径：{raw:?}")));
    }
    if raw.contains(':') {
        return Err(UpdateError::Archive(format!(
            "拒绝含盘符/ADS 的路径：{raw:?}"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(UpdateError::Archive(format!("路径含非法控制字符：{raw:?}")));
    }

    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(UpdateError::Archive("压缩包目录项为空".into()));
    }

    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(UpdateError::Archive(format!("拒绝越界路径段：{raw:?}")));
        }
        if seg.ends_with('.') || seg.ends_with(' ') || is_windows_reserved_name(seg) {
            return Err(UpdateError::Archive(format!("拒绝非法文件名：{seg:?}")));
        }
        for ch in seg.chars() {
            if matches!(ch, '<' | '>' | '"' | '|' | '?' | '*') {
                return Err(UpdateError::Archive(format!("路径含非法字符 {ch:?}")));
            }
        }
        if !seg.contains(' ') && !seg.contains("..") {
            validate_safe_segment(seg)
                .map_err(|err| UpdateError::Archive(format!("路径段不合法：{err}")))?;
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

fn strip_optional_single_root(paths: &[String]) -> Option<String> {
    let mut common: Option<&str> = None;
    for path in paths {
        let (first, _) = path.split_once('/')?;
        match common {
            None => common = Some(first),
            Some(prev) if prev.eq_ignore_ascii_case(first) => {}
            Some(_) => return None,
        }
    }
    common.map(str::to_owned)
}

fn is_allowlisted(rel: &str) -> bool {
    PORTABLE_UPDATE_ALLOWLIST
        .iter()
        .any(|allowed| rel.eq_ignore_ascii_case(allowed))
}

fn is_protected_portable_entry(rel: &str) -> bool {
    let first = rel.split('/').next().unwrap_or(rel);
    first.eq_ignore_ascii_case("portable")
        || first.eq_ignore_ascii_case(".portable")
        || first.eq_ignore_ascii_case("nianova-data")
}

/// Extracts only allowlisted files from a portable `.zip` into `staging_dir`.
///
/// Supports both flat zip roots and single top-level folder archives produced by
/// `Compress-Archive -LiteralPath $portableDir`.
pub fn extract_portable_zip_safely(zip_path: &Path, staging_dir: &Path) -> Result<Vec<String>> {
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|err| UpdateError::Archive(format!("无法打开便携更新包：{err}")))?;

    // First pass: validate every entry name and detect optional single top-level wrapper dir.
    let mut file_entries: Vec<(usize, String)> = Vec::new();
    let mut total_uncompressed = 0u64;

    for idx in 0..archive.len() {
        let entry = archive
            .by_index(idx)
            .map_err(|err| UpdateError::Archive(format!("读取压缩条目失败：{err}")))?;
        let raw_name = entry.name().to_owned();
        let is_dir = entry.is_dir() || raw_name.ends_with('/') || raw_name.ends_with('\\');
        // Reject symlinks stored via Unix mode bits.
        if let Some(mode) = entry.unix_mode()
            && (mode & 0o170000) == 0o120000
        {
            return Err(UpdateError::Archive(format!(
                "拒绝符号链接条目：{raw_name:?}"
            )));
        }
        let validated = validate_portable_rel_path(&raw_name)?;
        if is_dir {
            continue;
        }
        let size = entry.size();
        if size > MAX_SINGLE_FILE_BYTES {
            return Err(UpdateError::Archive(format!(
                "单文件解压体积超过上限：{validated} ({size} 字节)"
            )));
        }
        total_uncompressed = total_uncompressed.saturating_add(size);
        if total_uncompressed > MAX_PORTABLE_UNCOMPRESSED_BYTES {
            return Err(UpdateError::Archive(
                "便携更新包解压总大小超出安全上限".into(),
            ));
        }
        file_entries.push((idx, validated));
    }

    if file_entries.is_empty() {
        return Err(UpdateError::Archive("便携更新包为空".into()));
    }

    let rel_paths: Vec<String> = file_entries.iter().map(|(_, p)| p.clone()).collect();
    let wrapper_prefix = strip_optional_single_root(&rel_paths);

    if staging_dir.exists() {
        fs::remove_dir_all(staging_dir)?;
    }
    fs::create_dir_all(staging_dir)?;

    let mut extracted = Vec::new();
    let mut extracted_bytes = 0u64;

    for (idx, full_rel) in file_entries {
        let rel = match wrapper_prefix.as_deref() {
            Some(prefix) => full_rel
                .split_once('/')
                .filter(|(head, _)| head.eq_ignore_ascii_case(prefix))
                .map(|(_, tail)| tail.to_owned())
                .unwrap_or(full_rel),
            None => full_rel,
        };
        if is_protected_portable_entry(&rel) || !is_allowlisted(&rel) {
            tracing::debug!(entry = %rel, "skipping non-allowlisted portable zip entry");
            continue;
        }

        let canonical_name = PORTABLE_UPDATE_ALLOWLIST
            .iter()
            .copied()
            .find(|a| a.eq_ignore_ascii_case(&rel))
            .expect("allowlisted");
        let dest = staging_dir.join(canonical_name);

        let entry = archive
            .by_index(idx)
            .map_err(|err| UpdateError::Archive(format!("解压条目失败：{err}")))?;
        let mut out = File::create(&dest)?;
        let copied = io::copy(&mut entry.take(MAX_SINGLE_FILE_BYTES + 1), &mut out)?;
        if copied > MAX_SINGLE_FILE_BYTES {
            let _ = fs::remove_dir_all(staging_dir);
            return Err(UpdateError::Archive(format!(
                "文件 {canonical_name} 实际解压大小超过安全上限"
            )));
        }
        extracted_bytes = extracted_bytes.saturating_add(copied);
        if extracted_bytes > MAX_PORTABLE_UNCOMPRESSED_BYTES {
            let _ = fs::remove_dir_all(staging_dir);
            return Err(UpdateError::Archive(
                "便携更新包实际解压总大小超出安全上限".into(),
            ));
        }
        out.sync_all()?;
        extracted.push(canonical_name.to_owned());
    }

    if !extracted.iter().any(|name| name == "nianova-app.exe") {
        let _ = fs::remove_dir_all(staging_dir);
        return Err(UpdateError::Archive(
            "便携更新包缺少 nianova-app.exe".into(),
        ));
    }

    Ok(extracted)
}

fn backup_path_for(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let candidate = target.with_file_name(format!("{name}.old"));
    if !candidate.exists() {
        return candidate;
    }
    if fs::remove_file(&candidate).is_ok() {
        return candidate;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    target.with_file_name(format!("{name}.{nanos}.old"))
}

fn is_sharing_violation(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied || matches!(err.raw_os_error(), Some(5 | 32))
}

/// Atomically swaps staged allowlisted portable files into `exe_dir` using rename-aside + rollback.
///
/// The `.old` backup of `nianova-app.exe` is intentionally left on disk until the newly launched
/// process completes startup and invokes [`cleanup_portable_update_artifacts`].
pub fn apply_portable_staged(exe_dir: &Path, staging_dir: &Path) -> Result<ApplyPortableOutcome> {
    apply_portable_staged_with_mode(exe_dir, staging_dir, false)
}

/// Same as [`apply_portable_staged`], and when `uninstall_old_first` is `true` (breaking update),
/// also moves aside previously managed allowlisted files absent from the new package before
/// installing the new files. `portable`, `.portable`, and `nianova-data/` are never touched.
pub fn apply_portable_staged_with_mode(
    exe_dir: &Path,
    staging_dir: &Path,
    uninstall_old_first: bool,
) -> Result<ApplyPortableOutcome> {
    if !is_dir_writable(exe_dir) {
        return Err(UpdateError::Apply(format!(
            "便携版目录不可写，无法完成更新：{}",
            exe_dir.display()
        )));
    }
    let staged_app = staging_dir.join("nianova-app.exe");
    if !staged_app.is_file() {
        return Err(UpdateError::Apply(
            "暂存更新目录缺少 nianova-app.exe".into(),
        ));
    }

    let mut outcome = ApplyPortableOutcome::default();

    if uninstall_old_first {
        for &name in PORTABLE_UPDATE_ALLOWLIST {
            if name == "nianova-app.exe" || staging_dir.join(name).is_file() {
                continue;
            }
            let target = exe_dir.join(name);
            if !target.is_file() {
                continue;
            }
            let bak = backup_path_for(&target);
            match fs::rename(&target, &bak) {
                Ok(()) => {}
                Err(err) if name == "nianova-indexd.exe" && is_sharing_violation(&err) => {
                    tracing::warn!(error = %err, "old nianova-indexd.exe is locked during breaking portable update");
                    outcome.skipped_locked_files.push(name.to_owned());
                }
                Err(err) => {
                    return Err(UpdateError::Apply(format!(
                        "无法卸载旧版本文件 {name}：{err}"
                    )));
                }
            }
        }
    }

    // 1. Swap nianova-app.exe first (Windows allows renaming a running executable).
    let target_app = exe_dir.join("nianova-app.exe");
    let app_backup = if target_app.exists() {
        let bak = backup_path_for(&target_app);
        fs::rename(&target_app, &bak).map_err(|err| {
            UpdateError::Apply(format!(
                "无法重命名现有主程序 {}：{err}",
                target_app.display()
            ))
        })?;
        Some(bak)
    } else {
        None
    };

    if let Err(err) = fs::rename(&staged_app, &target_app) {
        if let Some(bak) = app_backup {
            let _ = fs::rename(&bak, &target_app);
        }
        return Err(UpdateError::Apply(format!(
            "写入新版 nianova-app.exe 失败，已自动回滚：{err}"
        )));
    }
    outcome.replaced_files.push("nianova-app.exe".into());

    // 2. Replace remaining allowlisted files best-effort / rollback-safe.
    for &name in PORTABLE_UPDATE_ALLOWLIST {
        if name == "nianova-app.exe" {
            continue;
        }
        let staged = staging_dir.join(name);
        if !staged.is_file() {
            continue;
        }
        let target = exe_dir.join(name);
        let backup = if target.exists() {
            let bak = backup_path_for(&target);
            match fs::rename(&target, &bak) {
                Ok(()) => Some(bak),
                Err(err) if name == "nianova-indexd.exe" && is_sharing_violation(&err) => {
                    tracing::warn!(error = %err, "nianova-indexd.exe is locked; skipping in portable update");
                    outcome.skipped_locked_files.push(name.to_owned());
                    continue;
                }
                Err(err) => {
                    return Err(UpdateError::Apply(format!("无法替换文件 {name}：{err}")));
                }
            }
        } else {
            None
        };
        if let Err(err) = fs::rename(&staged, &target) {
            if let Some(bak) = backup {
                let _ = fs::rename(&bak, &target);
            }
            if name == "nianova-indexd.exe" && is_sharing_violation(&err) {
                outcome.skipped_locked_files.push(name.to_owned());
                continue;
            }
            return Err(UpdateError::Apply(format!(
                "写入新版 {name} 失败，已回滚该文件：{err}"
            )));
        }
        outcome.replaced_files.push(name.to_owned());
    }

    Ok(outcome)
}

/// Removes `.old` backup files and the portable staging directory after successful startup.
pub fn cleanup_portable_update_artifacts(exe_dir: &Path) {
    let staging = exe_dir.join(STAGING_DIR_NAME);
    if staging.exists()
        && let Err(err) = fs::remove_dir_all(&staging)
    {
        tracing::debug!(error = %err, path = %staging.display(), "failed to remove update staging dir");
    }

    let Ok(entries) = fs::read_dir(exe_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if path.is_file()
            && name.ends_with(".old")
            && (name.starts_with("nianova-app.exe")
                || name.starts_with("nianova-indexd.exe")
                || name.starts_with("readme.txt")
                || name.starts_with("license"))
            && let Err(err) = fs::remove_file(&path)
        {
            tracing::debug!(error = %err, path = %path.display(), "failed to remove stale .old artifact");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for &(name, bytes) in entries {
            writer.start_file(name, opts).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn extract_portable_zip_unwraps_root_and_preserves_protected_entries() {
        let tmp = TempDir::new().unwrap();
        let zip_path = tmp.path().join("portable.zip");
        let staging = tmp.path().join("staging");
        write_zip(
            &zip_path,
            &[
                ("nianova-0.3.0-x64-portable/nianova-app.exe", b"NEW-APP"),
                ("nianova-0.3.0-x64-portable/nianova-indexd.exe", b"NEW-IDX"),
                ("nianova-0.3.0-x64-portable/README.txt", b"NEW-README"),
                ("nianova-0.3.0-x64-portable/portable", b"MARKER"),
                (
                    "nianova-0.3.0-x64-portable/nianova-data/data/nianova.db",
                    b"DO-NOT-EXTRACT",
                ),
                ("nianova-0.3.0-x64-portable/extra.dll", b"IGNORED"),
            ],
        );

        let files = extract_portable_zip_safely(&zip_path, &staging).unwrap();
        assert_eq!(
            files,
            vec!["nianova-app.exe", "nianova-indexd.exe", "README.txt"]
        );
        assert_eq!(
            fs::read(staging.join("nianova-app.exe")).unwrap(),
            b"NEW-APP"
        );
        assert!(!staging.join("portable").exists());
        assert!(!staging.join("nianova-data").exists());
        assert!(!staging.join("extra.dll").exists());
    }

    #[test]
    fn extract_portable_zip_rejects_zip_slip_and_missing_app_exe() {
        let tmp = TempDir::new().unwrap();
        let evil_zip = tmp.path().join("evil.zip");
        let staging = tmp.path().join("staging");
        write_zip(&evil_zip, &[("../escape.exe", b"EVIL")]);
        assert!(matches!(
            extract_portable_zip_safely(&evil_zip, &staging),
            Err(UpdateError::Archive(_))
        ));

        let missing_exe_zip = tmp.path().join("missing.zip");
        write_zip(&missing_exe_zip, &[("README.txt", b"hello")]);
        assert!(matches!(
            extract_portable_zip_safely(&missing_exe_zip, &staging),
            Err(UpdateError::Archive(_))
        ));

        for bad in ["", "/abs", "C:\\abs", "a/../b", "dir/CON.txt", "a:ads"] {
            assert!(
                validate_portable_rel_path(bad).is_err(),
                "expected reject: {bad}"
            );
        }
    }

    #[test]
    fn apply_portable_staged_swaps_preserves_data_and_cleans_old() {
        let tmp = TempDir::new().unwrap();
        let exe_dir = tmp.path().join("portable");
        let staging = exe_dir.join(STAGING_DIR_NAME).join("0.3.0");
        fs::create_dir_all(exe_dir.join("nianova-data").join("data")).unwrap();
        fs::create_dir_all(&staging).unwrap();

        fs::write(exe_dir.join("portable"), b"").unwrap();
        fs::write(
            exe_dir.join("nianova-data").join("data").join("nianova.db"),
            b"USER-DATA",
        )
        .unwrap();
        fs::write(exe_dir.join("nianova-app.exe"), b"OLD-APP").unwrap();
        fs::write(exe_dir.join("nianova-indexd.exe"), b"OLD-IDX").unwrap();
        fs::write(exe_dir.join("README.txt"), b"OLD-README").unwrap();

        fs::write(staging.join("nianova-app.exe"), b"NEW-APP").unwrap();
        fs::write(staging.join("nianova-indexd.exe"), b"NEW-IDX").unwrap();
        fs::write(staging.join("README.txt"), b"NEW-README").unwrap();

        let outcome = apply_portable_staged(&exe_dir, &staging).unwrap();
        assert_eq!(
            outcome.replaced_files,
            vec!["nianova-app.exe", "nianova-indexd.exe", "README.txt"]
        );
        assert!(outcome.skipped_locked_files.is_empty());
        assert_eq!(
            fs::read(exe_dir.join("nianova-app.exe")).unwrap(),
            b"NEW-APP"
        );
        assert_eq!(
            fs::read(exe_dir.join("nianova-app.exe.old")).unwrap(),
            b"OLD-APP"
        );
        assert_eq!(
            fs::read(exe_dir.join("nianova-data").join("data").join("nianova.db")).unwrap(),
            b"USER-DATA"
        );
        assert!(exe_dir.join("portable").is_file());

        cleanup_portable_update_artifacts(&exe_dir);
        assert!(!exe_dir.join("nianova-app.exe.old").exists());
        assert!(!exe_dir.join(STAGING_DIR_NAME).exists());
        assert!(exe_dir.join("portable").is_file());
    }

    #[test]
    fn breaking_portable_update_retires_removed_allowlisted_files_and_keeps_data() {
        let tmp = TempDir::new().unwrap();
        let exe_dir = tmp.path().join("portable");
        let staging = exe_dir.join(STAGING_DIR_NAME).join("0.3.0");
        fs::create_dir_all(exe_dir.join("nianova-data").join("data")).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(exe_dir.join("portable"), b"").unwrap();
        fs::write(
            exe_dir.join("nianova-data").join("data").join("nianova.db"),
            b"KEEP",
        )
        .unwrap();
        fs::write(exe_dir.join("nianova-app.exe"), b"OLD-APP").unwrap();
        fs::write(exe_dir.join("LICENSE"), b"OLD-LICENSE").unwrap();
        fs::write(staging.join("nianova-app.exe"), b"NEW-APP").unwrap();

        apply_portable_staged_with_mode(&exe_dir, &staging, true).unwrap();
        assert_eq!(
            fs::read(exe_dir.join("nianova-app.exe")).unwrap(),
            b"NEW-APP"
        );
        assert!(!exe_dir.join("LICENSE").exists());
        assert!(exe_dir.join("LICENSE.old").is_file());
        cleanup_portable_update_artifacts(&exe_dir);
        assert!(!exe_dir.join("LICENSE.old").exists());
        assert!(exe_dir.join("portable").is_file());
        assert_eq!(
            fs::read(exe_dir.join("nianova-data").join("data").join("nianova.db")).unwrap(),
            b"KEEP"
        );
    }
}

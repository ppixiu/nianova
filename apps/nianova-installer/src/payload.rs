//! Self-contained tail-appended gzip+postcard SFX bundle format and safe extraction.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use nianova_ext_sdk::{is_windows_reserved_name, validate_safe_segment};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

const TRAILER_MAGIC: &[u8; 8] = b"NVPAK001";
const TRAILER_VERSION: u32 = 2;
pub const TRAILER_SIZE: usize = 60;
const _: () = assert!(8 + 4 + 8 + 8 + 32 == TRAILER_SIZE);

pub const MAX_COMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SEGMENT_BYTES: usize = 128;

pub const MANIFEST_FILENAME: &str = "installed-manifest.json";
pub const STAGED_INDEXD_FILENAME: &str = "nianova-indexd.exe.new";
pub const MANAGED_UNINSTALL_FILES: &[&str] = &[
    "nianova-app.exe",
    "nianova-indexd.exe",
    "README.txt",
    "LICENSE",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    /// Strictly parses a core `MAJOR.MINOR.PATCH` version (allowing an optional leading `v`/`V`).
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let core = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let mut parts = core.split('.');
        let major_s = parts.next()?;
        let minor_s = parts.next()?;
        let patch_s = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        for seg in [major_s, minor_s, patch_s] {
            if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        Some(Self {
            major: major_s.parse::<u64>().ok()?,
            minor: minor_s.parse::<u64>().ok()?,
            patch: patch_s.parse::<u64>().ok()?,
        })
    }
}

impl std::fmt::Display for SemVer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpgradeKind {
    Fresh,
    InPlaceUpgrade {
        from: String,
        to: String,
    },
    Reinstall {
        version: String,
    },
    IncompatibleMajorOrPolicy {
        from: String,
        to: String,
        reason: String,
    },
    Downgrade {
        from: String,
        to: String,
    },
}

/// Classifies installing `target_version` over an optional `existing_version` with an optional
/// `min_compatible_version` compatibility floor.
pub fn classify_upgrade(
    existing_version: Option<&str>,
    target_version: &str,
    min_compatible_version: Option<&str>,
) -> UpgradeKind {
    let Some(existing_raw) = existing_version else {
        return UpgradeKind::Fresh;
    };
    let from = existing_raw.trim().to_owned();
    let to = target_version.trim().to_owned();

    let (Some(existing), Some(target)) = (SemVer::parse(&from), SemVer::parse(&to)) else {
        return UpgradeKind::IncompatibleMajorOrPolicy {
            from,
            to,
            reason: "版本号格式无法识别".to_owned(),
        };
    };

    if target == existing {
        return UpgradeKind::Reinstall { version: to };
    }
    if target < existing {
        return UpgradeKind::Downgrade { from, to };
    }
    if let Some(min_raw) = min_compatible_version
        && let Some(min_ver) = SemVer::parse(min_raw)
        && existing < min_ver
    {
        return UpgradeKind::IncompatibleMajorOrPolicy {
            from,
            to,
            reason: format!("低于新版本最低兼容版本 v{min_ver}"),
        };
    }
    if target.major != existing.major {
        return UpgradeKind::IncompatibleMajorOrPolicy {
            from,
            to,
            reason: format!("跨大版本更新（v{} → v{}）", existing.major, target.major),
        };
    }

    UpgradeKind::InPlaceUpgrade { from, to }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexdExtractMode {
    Overwrite,
    StageNew,
    SkipExisting,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadFile {
    pub rel_path: String,
    pub sha256: [u8; 32],
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadArchive {
    pub version: String,
    pub min_compatible_version: Option<String>,
    pub files: Vec<PayloadFile>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trailer {
    pub payload_offset: u64,
    pub payload_len: u64,
    pub payload_sha256: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackSummary {
    pub version: String,
    pub min_compatible_version: Option<String>,
    pub file_count: usize,
    pub uncompressed_bytes: u64,
    pub compressed_bytes: u64,
    pub total_bytes: u64,
    pub payload_sha256: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledManifest {
    pub version: String,
    pub files: Vec<String>,
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            written: 0,
        }
    }

    fn finish(self) -> (W, u64, [u8; 32]) {
        let digest = self.hasher.finalize().into();
        (self.inner, self.written, digest)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Validates and normalizes a relative archive path using `/` separators.
///
/// Rejects empty strings, leading/trailing separators, drive prefixes or `:`,
/// `.` or `..` segments, control/NUL bytes, Windows-illegal filename characters,
/// trailing dots or spaces on any segment, and Windows reserved device names.
pub fn validate_rel_path(raw: &str) -> Result<String> {
    if raw.is_empty() {
        bail!("archive path cannot be empty");
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        bail!("archive path cannot be absolute: {raw:?}");
    }
    if raw.ends_with('/') || raw.ends_with('\\') {
        bail!("archive path cannot end with a separator: {raw:?}");
    }
    if raw.contains(':') {
        bail!("archive path cannot contain ':' (drive or ADS prefix): {raw:?}");
    }
    if raw.chars().any(char::is_control) {
        bail!("archive path contains control or NUL characters: {raw:?}");
    }

    let normalized = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in normalized.split('/') {
        if seg.is_empty() {
            bail!("archive path contains empty segment: {raw:?}");
        }
        if seg == "." || seg == ".." {
            bail!("archive path contains traversal segment {seg:?}: {raw:?}");
        }
        if seg.len() > MAX_SEGMENT_BYTES {
            bail!("archive path segment exceeds {MAX_SEGMENT_BYTES} bytes: {seg:?}");
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            bail!("archive path segment cannot end with '.' or space: {seg:?}");
        }
        for ch in seg.chars() {
            if matches!(ch, '<' | '>' | '"' | '|' | '?' | '*') {
                bail!("archive path segment contains illegal character {ch:?}: {seg:?}");
            }
        }
        if is_windows_reserved_name(seg) {
            bail!("archive path segment uses Windows reserved device name: {seg:?}");
        }
        // Reuse SDK segment validator strictly when segment has no internal ASCII spaces.
        if !seg.contains(' ') && !seg.contains("..") {
            validate_safe_segment(seg).map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn is_transient_persist_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5) | Some(32) | Some(183))
}

/// Atomically persists `tmp` to `target`, retrying transient lock/sharing failures
/// (Windows `ERROR_ACCESS_DENIED` 5, `ERROR_SHARING_VIOLATION` 32, `ERROR_ALREADY_EXISTS` 183,
/// and `ErrorKind::PermissionDenied`) with backoff for up to ~5 seconds.
/// Reuses `PersistError::file` on each retry so the temporary file handle is never dropped.
pub fn persist_with_retry(tmp: NamedTempFile, target: &Path) -> io::Result<()> {
    if fs::symlink_metadata(target).is_ok_and(|m| m.is_dir()) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "cannot persist file over existing directory: {}",
                target.display()
            ),
        ));
    }
    let mut tmp = tmp;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut backoff = std::time::Duration::from_millis(50);
    loop {
        match tmp.persist(target) {
            Ok(_) => return Ok(()),
            Err(persist_err) => {
                let tempfile::PersistError { error, file } = persist_err;
                tmp = file;
                if !is_transient_persist_error(&error)
                    || fs::symlink_metadata(target).is_ok_and(|m| m.is_dir())
                {
                    return Err(error);
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Err(error);
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(backoff.min(remaining));
                backoff = (backoff * 2).min(std::time::Duration::from_millis(250));
            }
        }
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn encode_trailer(trailer: Trailer) -> [u8; TRAILER_SIZE] {
    let mut buf = [0u8; TRAILER_SIZE];
    buf[0..8].copy_from_slice(TRAILER_MAGIC);
    buf[8..12].copy_from_slice(&TRAILER_VERSION.to_le_bytes());
    buf[12..20].copy_from_slice(&trailer.payload_offset.to_le_bytes());
    buf[20..28].copy_from_slice(&trailer.payload_len.to_le_bytes());
    buf[28..60].copy_from_slice(&trailer.payload_sha256);
    buf
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let entry = entry.with_context(|| format!("failed to iterate {}", dir.display()))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("failed to stat {}", path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_files_recursive(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .with_context(|| format!("path escaped input_dir: {}", path.display()))?;
            let rel_str = rel
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path in input_dir: {}", rel.display()))?;
            let valid = validate_rel_path(rel_str)?;
            out.push((valid, path));
        }
    }
    Ok(())
}

/// Packs `stub_path` + gzip-compressed postcard archive of `input_dir` + 60-byte trailer
/// atomically into `out_path`.
pub fn pack_installer(
    stub_path: &Path,
    input_dir: &Path,
    out_path: &Path,
    version: &str,
    min_compatible_version: Option<&str>,
) -> Result<PackSummary> {
    let trimmed_version = version.trim();
    if trimmed_version.is_empty() {
        bail!("package version cannot be empty");
    }
    validate_safe_segment(trimmed_version)
        .map_err(|e| anyhow::anyhow!("invalid package version {trimmed_version:?}: {e}"))?;

    let normalized_min_compat = match min_compatible_version {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed = SemVer::parse(raw).ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid --min-compatible-version {raw:?}: expected MAJOR.MINOR.PATCH"
                )
            })?;
            Some(parsed.to_string())
        }
        _ => None,
    };

    if read_trailer(stub_path)?.is_some() {
        bail!(
            "refusing to pack using a stub that already contains an embedded payload: {}",
            stub_path.display()
        );
    }

    let mut entries = Vec::new();
    collect_files_recursive(input_dir, input_dir, &mut entries)?;
    if entries.is_empty() {
        bail!(
            "input directory contains no regular files: {}",
            input_dir.display()
        );
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut files = Vec::with_capacity(entries.len());
    let mut seen_lower = HashSet::with_capacity(entries.len());
    let mut uncompressed_bytes: u64 = 0;

    for (rel_path, disk_path) in entries {
        let lower = rel_path.to_lowercase();
        if !seen_lower.insert(lower) {
            bail!("duplicate case-insensitive archive path: {rel_path}");
        }
        let bytes = fs::read(&disk_path)
            .with_context(|| format!("failed to read input file {}", disk_path.display()))?;
        uncompressed_bytes = uncompressed_bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| anyhow::anyhow!("archive size overflow"))?;
        if uncompressed_bytes > MAX_UNCOMPRESSED_BYTES {
            bail!(
                "archive uncompressed size exceeds safety limit ({MAX_UNCOMPRESSED_BYTES} bytes)"
            );
        }
        let sha256 = sha256_bytes(&bytes);
        files.push(PayloadFile {
            rel_path,
            sha256,
            bytes,
        });
    }

    let archive = PayloadArchive {
        version: trimmed_version.to_owned(),
        min_compatible_version: normalized_min_compat.clone(),
        files,
    };
    let postcard_bytes =
        postcard::to_stdvec(&archive).context("failed to encode payload archive")?;

    let out_parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(out_parent)
        .with_context(|| format!("failed to create output directory {}", out_parent.display()))?;

    let mut tmp = NamedTempFile::new_in(out_parent)
        .with_context(|| format!("failed to create temp file in {}", out_parent.display()))?;
    let mut stub_file = BufReader::new(
        File::open(stub_path)
            .with_context(|| format!("failed to open stub {}", stub_path.display()))?,
    );
    let payload_offset =
        io::copy(&mut stub_file, tmp.as_file_mut()).context("failed to copy installer stub")?;

    let hashing = HashingWriter::new(BufWriter::new(tmp.as_file_mut()));
    let mut encoder = GzEncoder::new(hashing, Compression::best());
    encoder
        .write_all(&postcard_bytes)
        .context("failed to compress payload archive")?;
    let hashing = encoder.finish().context("failed to finish gzip stream")?;
    let (mut buf_writer, payload_len, payload_sha256) = hashing.finish();
    buf_writer
        .flush()
        .context("failed to flush compressed payload")?;
    drop(buf_writer);

    if payload_len == 0 || payload_len > MAX_COMPRESSED_BYTES {
        bail!("compressed payload size {payload_len} is out of allowed bounds");
    }

    let trailer = Trailer {
        payload_offset,
        payload_len,
        payload_sha256,
    };
    tmp.as_file_mut()
        .write_all(&encode_trailer(trailer))
        .context("failed to write bundle trailer")?;
    tmp.as_file_mut()
        .flush()
        .context("failed to flush bundle")?;
    tmp.as_file_mut()
        .sync_all()
        .context("failed to sync bundle")?;
    tmp.persist(out_path)
        .map_err(|e| e.error)
        .with_context(|| format!("failed to persist bundle to {}", out_path.display()))?;

    let total_bytes = payload_offset
        .saturating_add(payload_len)
        .saturating_add(TRAILER_SIZE as u64);
    Ok(PackSummary {
        version: trimmed_version.to_owned(),
        min_compatible_version: normalized_min_compat,
        file_count: archive.files.len(),
        uncompressed_bytes,
        compressed_bytes: payload_len,
        total_bytes,
        payload_sha256,
    })
}

/// Reads and validates the trailing 60-byte `NVPAK001` footer.
///
/// Returns `Ok(None)` if the file does not end with the `NVPAK001` magic (for example,
/// when running as a bare stub or installed `uninstall.exe`). Returns `Err` if the magic
/// matches but the header version or offsets are corrupted or out of bounds.
pub fn read_trailer(exe_path: &Path) -> Result<Option<Trailer>> {
    let mut file =
        File::open(exe_path).with_context(|| format!("failed to open {}", exe_path.display()))?;
    let file_len = file
        .metadata()
        .with_context(|| format!("failed to stat {}", exe_path.display()))?
        .len();
    if file_len < TRAILER_SIZE as u64 {
        return Ok(None);
    }

    let trailer_pos = file_len - TRAILER_SIZE as u64;
    file.seek(SeekFrom::Start(trailer_pos))
        .context("failed to seek to bundle trailer")?;
    let mut buf = [0u8; TRAILER_SIZE];
    file.read_exact(&mut buf)
        .context("failed to read bundle trailer")?;

    if &buf[0..8] != TRAILER_MAGIC {
        return Ok(None);
    }
    let version = u32::from_le_bytes(buf[8..12].try_into().expect("slice len 4"));
    if version != TRAILER_VERSION {
        bail!("unsupported bundle trailer version: {version}");
    }
    let payload_offset = u64::from_le_bytes(buf[12..20].try_into().expect("slice len 8"));
    let payload_len = u64::from_le_bytes(buf[20..28].try_into().expect("slice len 8"));
    let payload_sha256: [u8; 32] = buf[28..60].try_into().expect("slice len 32");

    if payload_len == 0 || payload_len > MAX_COMPRESSED_BYTES {
        bail!("bundle trailer payload_len out of bounds: {payload_len}");
    }
    let end = payload_offset
        .checked_add(payload_len)
        .ok_or_else(|| anyhow::anyhow!("bundle trailer offset overflow"))?;
    if end != trailer_pos {
        bail!(
            "bundle trailer bounds mismatch: offset({payload_offset}) + len({payload_len}) != trailer_pos({trailer_pos})"
        );
    }

    Ok(Some(Trailer {
        payload_offset,
        payload_len,
        payload_sha256,
    }))
}

/// Reads the compressed payload, verifies its SHA-256 against the trailer, decompresses
/// with strict bomb protection, and verifies every file's path and SHA-256 digest.
pub fn read_and_verify_archive(exe_path: &Path) -> Result<(Trailer, PayloadArchive)> {
    let trailer = read_trailer(exe_path)?
        .ok_or_else(|| anyhow::anyhow!("no embedded Nianova installer payload found"))?;

    let mut file =
        File::open(exe_path).with_context(|| format!("failed to open {}", exe_path.display()))?;
    file.seek(SeekFrom::Start(trailer.payload_offset))
        .context("failed to seek to bundle payload")?;

    let mut compressed = Vec::with_capacity(trailer.payload_len.min(64 * 1024 * 1024) as usize);
    file.take(trailer.payload_len)
        .read_to_end(&mut compressed)
        .context("failed to read bundle payload")?;
    if compressed.len() as u64 != trailer.payload_len {
        bail!("truncated bundle payload");
    }

    let actual_sha = sha256_bytes(&compressed);
    if actual_sha != trailer.payload_sha256 {
        bail!(
            "payload SHA-256 mismatch: expected {}, got {}",
            hex_encode(&trailer.payload_sha256),
            hex_encode(&actual_sha)
        );
    }

    let decoder = GzDecoder::new(compressed.as_slice());
    let mut decompressed = Vec::new();
    decoder
        .take(MAX_UNCOMPRESSED_BYTES + 1)
        .read_to_end(&mut decompressed)
        .context("failed to decompress bundle payload")?;
    if decompressed.len() as u64 > MAX_UNCOMPRESSED_BYTES {
        bail!("decompressed payload exceeds safety limit ({MAX_UNCOMPRESSED_BYTES} bytes)");
    }

    let archive: PayloadArchive =
        postcard::from_bytes(&decompressed).context("failed to decode payload archive")?;
    if archive.version.trim().is_empty() {
        bail!("archive version cannot be empty");
    }
    if archive.files.is_empty() {
        bail!("archive contains no files");
    }

    let mut seen_lower = HashSet::with_capacity(archive.files.len());
    let mut total_raw: u64 = 0;
    for entry in &archive.files {
        let valid_rel = validate_rel_path(&entry.rel_path)?;
        if valid_rel != entry.rel_path {
            bail!("non-normalized archive path stored: {:?}", entry.rel_path);
        }
        if !seen_lower.insert(valid_rel.to_lowercase()) {
            bail!("duplicate case-insensitive archive path: {valid_rel}");
        }
        total_raw = total_raw
            .checked_add(entry.bytes.len() as u64)
            .ok_or_else(|| anyhow::anyhow!("archive file size overflow"))?;
        if total_raw > MAX_UNCOMPRESSED_BYTES {
            bail!("archive total file bytes exceed safety limit ({MAX_UNCOMPRESSED_BYTES})");
        }
        let digest = sha256_bytes(&entry.bytes);
        if digest != entry.sha256 {
            bail!("SHA-256 mismatch for archive file {}", entry.rel_path);
        }
    }

    Ok((trailer, archive))
}

/// Copies the lean executable stub (`0..payload_offset`) atomically to `out_stub`.
///
/// If `exe_path` has no trailing payload, copies the entire file.
pub fn extract_stub_to(exe_path: &Path, out_stub: &Path) -> Result<()> {
    let copy_len = match read_trailer(exe_path)? {
        Some(trailer) => trailer.payload_offset,
        None => fs::metadata(exe_path)
            .with_context(|| format!("failed to stat {}", exe_path.display()))?
            .len(),
    };

    let parent = out_stub
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let mut tmp = NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to create temp stub in {}", parent.display()))?;
    let src =
        File::open(exe_path).with_context(|| format!("failed to open {}", exe_path.display()))?;
    let copied = io::copy(&mut src.take(copy_len), tmp.as_file_mut())
        .context("failed to copy lean installer stub")?;
    if copied != copy_len {
        bail!("short copy while extracting stub: {copied} != {copy_len}");
    }
    tmp.as_file_mut().flush().context("failed to flush stub")?;
    tmp.as_file_mut()
        .sync_all()
        .context("failed to sync stub")?;
    persist_with_retry(tmp, out_stub)
        .with_context(|| format!("failed to persist stub to {}", out_stub.display()))?;
    Ok(())
}

/// Extracts every file in `archive` atomically into `dest_dir` and writes
/// `installed-manifest.json` recording the exact managed relative paths.
#[cfg_attr(not(test), allow(dead_code))]
pub fn extract_archive_to(
    archive: &PayloadArchive,
    dest_dir: &Path,
    on_progress: impl FnMut(&str, usize, usize),
) -> Result<Vec<PathBuf>> {
    extract_archive_with_staged_locked_exe(archive, dest_dir, false, on_progress)
}

/// Extracts `archive` into `dest_dir`, optionally writing `nianova-indexd.exe` as
/// `nianova-indexd.exe.new` so a running service binary does not trigger a sharing violation,
/// while still recording `"nianova-indexd.exe"` in `installed-manifest.json`.
pub fn extract_archive_with_staged_locked_exe(
    archive: &PayloadArchive,
    dest_dir: &Path,
    defer_indexd_overwrite: bool,
    on_progress: impl FnMut(&str, usize, usize),
) -> Result<Vec<PathBuf>> {
    let mode = if defer_indexd_overwrite {
        IndexdExtractMode::StageNew
    } else {
        IndexdExtractMode::Overwrite
    };
    extract_archive_with_options(archive, dest_dir, mode, on_progress)
}

/// Extracts `archive` into `dest_dir` with explicit handling for `nianova-indexd.exe`.
pub fn extract_archive_with_options(
    archive: &PayloadArchive,
    dest_dir: &Path,
    indexd_mode: IndexdExtractMode,
    mut on_progress: impl FnMut(&str, usize, usize),
) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(dest_dir)
        .with_context(|| format!("failed to create install directory {}", dest_dir.display()))?;

    let total = archive.files.len();
    let mut extracted_paths = Vec::with_capacity(total);
    let mut manifest_files = Vec::with_capacity(total);

    for (idx, file) in archive.files.iter().enumerate() {
        let valid_rel = validate_rel_path(&file.rel_path)?;
        let is_indexd = valid_rel.eq_ignore_ascii_case("nianova-indexd.exe");
        if is_indexd && indexd_mode == IndexdExtractMode::SkipExisting {
            let existing = dest_dir.join("nianova-indexd.exe");
            if existing.is_file() {
                manifest_files.push(valid_rel.clone());
            }
            on_progress(&valid_rel, idx + 1, total);
            continue;
        }

        let disk_rel = if is_indexd && indexd_mode == IndexdExtractMode::StageNew {
            STAGED_INDEXD_FILENAME
        } else {
            valid_rel.as_str()
        };
        let target = dest_dir.join(disk_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let parent = target
            .parent()
            .ok_or_else(|| anyhow::anyhow!("missing parent dir for {}", target.display()))?;
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;

        let mut tmp = NamedTempFile::new_in(parent)
            .with_context(|| format!("failed to create temp file in {}", parent.display()))?;
        tmp.as_file_mut()
            .write_all(&file.bytes)
            .with_context(|| format!("failed to write {}", target.display()))?;
        tmp.as_file_mut().flush().context("failed to flush file")?;
        persist_with_retry(tmp, &target)
            .with_context(|| format!("failed to replace {}", target.display()))?;

        manifest_files.push(valid_rel.clone());
        extracted_paths.push(target);
        on_progress(&valid_rel, idx + 1, total);
    }

    let manifest = InstalledManifest {
        version: archive.version.clone(),
        files: manifest_files,
    };
    let manifest_json =
        serde_json::to_vec_pretty(&manifest).context("failed to serialize installed manifest")?;
    let manifest_path = dest_dir.join(MANIFEST_FILENAME);
    let mut tmp = NamedTempFile::new_in(dest_dir)
        .with_context(|| format!("failed to create temp manifest in {}", dest_dir.display()))?;
    tmp.as_file_mut()
        .write_all(&manifest_json)
        .context("failed to write installed manifest")?;
    tmp.as_file_mut()
        .flush()
        .context("failed to flush manifest")?;
    persist_with_retry(tmp, &manifest_path)
        .with_context(|| format!("failed to persist manifest {}", manifest_path.display()))?;

    Ok(extracted_paths)
}

/// Reads `installed-manifest.json` from `install_dir` if it exists.
pub fn read_installed_manifest(install_dir: &Path) -> Result<Option<InstalledManifest>> {
    let manifest_path = install_dir.join(MANIFEST_FILENAME);
    if !manifest_path.exists() {
        return Ok(None);
    }
    let raw = fs::read(&manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    let manifest: InstalledManifest = serde_json::from_slice(&raw)
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
    for rel in &manifest.files {
        validate_rel_path(rel)?;
    }
    Ok(Some(manifest))
}

/// Removes only files installed by Nianova (from `installed-manifest.json`, or the
/// safe `MANAGED_UNINSTALL_FILES` fallback), removes now-empty subdirectories within
/// `install_dir`, and deletes `installed-manifest.json`.
pub fn remove_managed_files(install_dir: &Path) -> Result<usize> {
    remove_managed_files_excluding(install_dir, &[])
}

/// Same as [`remove_managed_files`], except any relative paths matching `skip_files`
/// (ASCII case-insensitive) are preserved on disk (for example a running `nianova-indexd.exe`
/// during an incompatible upgrade).
pub fn remove_managed_files_excluding(install_dir: &Path, skip_files: &[&str]) -> Result<usize> {
    let rel_files: Vec<String> = match read_installed_manifest(install_dir)? {
        Some(manifest) => manifest.files,
        None => MANAGED_UNINSTALL_FILES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    };

    let mut removed = 0usize;
    let mut dirs_to_prune: Vec<PathBuf> = Vec::new();
    for rel in &rel_files {
        let valid_rel = validate_rel_path(rel)?;
        if skip_files
            .iter()
            .any(|skip| valid_rel.eq_ignore_ascii_case(skip))
        {
            continue;
        }
        let path = install_dir.join(valid_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if path.is_file() {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
            removed += 1;
        }
        let mut cur = path.parent();
        while let Some(dir) = cur {
            if dir == install_dir {
                break;
            }
            if !dirs_to_prune.contains(&dir.to_path_buf()) {
                dirs_to_prune.push(dir.to_path_buf());
            }
            cur = dir.parent();
        }
    }

    // Remove deepest subdirectories first; non-recursive remove_dir leaves non-empty dirs intact.
    dirs_to_prune.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for dir in dirs_to_prune {
        if dir.is_dir() {
            let _ = fs::remove_dir(&dir);
        }
    }

    let manifest_path = install_dir.join(MANIFEST_FILENAME);
    if manifest_path.is_file() {
        fs::remove_file(&manifest_path)
            .with_context(|| format!("failed to remove {}", manifest_path.display()))?;
    }

    Ok(removed)
}

/// Estimates uncompressed size in KiB for Windows Uninstall registry `EstimatedSize`.
pub fn estimate_install_kib(archive: &PayloadArchive) -> u32 {
    let total_bytes: u64 = archive.files.iter().map(|f| f.bytes.len() as u64).sum();
    total_bytes.div_ceil(1024).min(u32::MAX as u64) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn payload_pack_verify_extract_and_stub_round_trip() {
        let tmp = TempDir::new().unwrap();
        let stub_path = tmp.path().join("stub.exe");
        let input_dir = tmp.path().join("input");
        let out_exe = tmp.path().join("NianovaSetup.exe");
        let install_dir = tmp.path().join("installed");
        let lean_stub = tmp.path().join("uninstall.exe");

        let stub_bytes = b"MZ-FAKE-STUB-BINARY-0123456789";
        fs::write(&stub_path, stub_bytes).unwrap();
        fs::create_dir_all(input_dir.join("sub")).unwrap();
        fs::write(input_dir.join("nianova-app.exe"), b"APP-PAYLOAD").unwrap();
        fs::write(input_dir.join("nianova-indexd.exe"), b"INDEXD-PAYLOAD").unwrap();
        fs::write(input_dir.join("sub").join("说明.txt"), "你好，Nianova！").unwrap();

        let summary =
            pack_installer(&stub_path, &input_dir, &out_exe, "0.2.0", Some("0.1.0")).unwrap();
        assert_eq!(summary.version, "0.2.0");
        assert_eq!(summary.min_compatible_version.as_deref(), Some("0.1.0"));
        assert_eq!(summary.file_count, 3);
        assert!(summary.compressed_bytes > 0);
        assert_eq!(
            summary.total_bytes,
            stub_bytes.len() as u64 + summary.compressed_bytes + TRAILER_SIZE as u64
        );

        let (trailer, archive) = read_and_verify_archive(&out_exe).unwrap();
        assert_eq!(trailer.payload_offset, stub_bytes.len() as u64);
        assert_eq!(trailer.payload_sha256, summary.payload_sha256);
        assert_eq!(archive.version, "0.2.0");
        assert_eq!(archive.min_compatible_version.as_deref(), Some("0.1.0"));
        assert_eq!(archive.files.len(), 3);

        let mut progress_steps = Vec::new();
        let extracted = extract_archive_with_staged_locked_exe(
            &archive,
            &install_dir,
            true,
            |rel, i, total| {
                progress_steps.push((rel.to_owned(), i, total));
            },
        )
        .unwrap();
        assert_eq!(extracted.len(), 3);
        assert_eq!(progress_steps.len(), 3);
        assert_eq!(
            fs::read(install_dir.join("nianova-app.exe")).unwrap(),
            b"APP-PAYLOAD"
        );
        assert!(!install_dir.join("nianova-indexd.exe").exists());
        assert_eq!(
            fs::read(install_dir.join(STAGED_INDEXD_FILENAME)).unwrap(),
            b"INDEXD-PAYLOAD"
        );
        assert_eq!(
            fs::read_to_string(install_dir.join("sub").join("说明.txt")).unwrap(),
            "你好，Nianova！"
        );

        let manifest = read_installed_manifest(&install_dir).unwrap().unwrap();
        assert_eq!(manifest.version, "0.2.0");
        assert_eq!(
            manifest.files,
            vec!["nianova-app.exe", "nianova-indexd.exe", "sub/说明.txt"]
        );

        // Full non-deferred extraction writes nianova-indexd.exe directly.
        let extracted_full = extract_archive_to(&archive, &install_dir, |_, _, _| {}).unwrap();
        assert_eq!(extracted_full.len(), 3);
        assert_eq!(
            fs::read(install_dir.join("nianova-indexd.exe")).unwrap(),
            b"INDEXD-PAYLOAD"
        );

        // Place an unrelated user file to prove uninstall never wipes non-managed files.
        fs::write(install_dir.join("keep-me.txt"), b"user").unwrap();
        let removed = remove_managed_files(&install_dir).unwrap();
        assert_eq!(removed, 3);
        assert!(!install_dir.join("nianova-app.exe").exists());
        assert!(!install_dir.join("nianova-indexd.exe").exists());
        assert!(!install_dir.join("sub").exists());
        assert!(!install_dir.join(MANIFEST_FILENAME).exists());
        assert!(install_dir.join("keep-me.txt").exists());

        extract_stub_to(&out_exe, &lean_stub).unwrap();
        assert_eq!(fs::read(&lean_stub).unwrap(), stub_bytes);
        assert!(read_trailer(&lean_stub).unwrap().is_none());
    }

    #[test]
    fn payload_rejects_tampered_sha256_bad_magic_and_traversal() {
        let tmp = TempDir::new().unwrap();
        let stub_path = tmp.path().join("stub.exe");
        let input_dir = tmp.path().join("input");
        let out_exe = tmp.path().join("bundle.exe");

        fs::write(&stub_path, b"STUB").unwrap();
        fs::create_dir_all(&input_dir).unwrap();
        fs::write(input_dir.join("README.txt"), b"hello world").unwrap();

        let _ = pack_installer(&stub_path, &input_dir, &out_exe, "0.1.0", None).unwrap();
        assert!(read_trailer(&stub_path).unwrap().is_none());
        assert!(pack_installer(&stub_path, &input_dir, &out_exe, "0.1.0", Some("bad")).is_err());

        // Reject outdated trailer version (v1) explicitly.
        let mut old_ver = fs::read(&out_exe).unwrap();
        let len = old_ver.len();
        old_ver[len - TRAILER_SIZE + 8..len - TRAILER_SIZE + 12]
            .copy_from_slice(&1u32.to_le_bytes());
        let old_ver_path = tmp.path().join("old-ver.exe");
        fs::write(&old_ver_path, &old_ver).unwrap();
        assert!(read_trailer(&old_ver_path).is_err());

        // Flip a byte inside the compressed payload region.
        let mut bytes = fs::read(&out_exe).unwrap();
        bytes[5] ^= 0xFF;
        let tampered = tmp.path().join("tampered.exe");
        fs::write(&tampered, &bytes).unwrap();
        assert!(read_and_verify_archive(&tampered).is_err());

        // Corrupt the magic bytes -> Ok(None).
        let mut bad_magic = fs::read(&out_exe).unwrap();
        let len = bad_magic.len();
        bad_magic[len - TRAILER_SIZE] = b'X';
        let bad_magic_path = tmp.path().join("bad-magic.exe");
        fs::write(&bad_magic_path, &bad_magic).unwrap();
        assert!(read_trailer(&bad_magic_path).unwrap().is_none());

        for invalid in [
            "",
            "/abs",
            "\\abs",
            "../evil",
            "a/../b",
            "./self",
            "C:\\abs",
            "dir/CON.txt",
            "nul",
            "bad\0name",
            "dir/bad:ads",
            "dir/trailing.",
            "dir/trailing ",
        ] {
            assert!(
                validate_rel_path(invalid).is_err(),
                "expected validate_rel_path to reject {invalid:?}"
            );
        }
        assert_eq!(validate_rel_path(r"sub\demo.txt").unwrap(), "sub/demo.txt");
    }

    #[test]
    fn semver_and_upgrade_classification_cases() {
        assert_eq!(
            SemVer::parse("1.2.3"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3
            })
        );
        assert_eq!(
            SemVer::parse("v0.2.10"),
            Some(SemVer {
                major: 0,
                minor: 2,
                patch: 10
            })
        );
        assert_eq!(SemVer::parse("1.2"), None);
        assert_eq!(SemVer::parse("1.2.3-beta"), None);
        assert_eq!(SemVer::parse("+1.2.3"), None);

        assert_eq!(classify_upgrade(None, "0.1.0", None), UpgradeKind::Fresh);
        assert_eq!(
            classify_upgrade(Some("0.1.0"), "0.1.1", None),
            UpgradeKind::InPlaceUpgrade {
                from: "0.1.0".into(),
                to: "0.1.1".into()
            }
        );
        assert_eq!(
            classify_upgrade(Some("0.1.0"), "0.2.0", Some("0.1.0")),
            UpgradeKind::InPlaceUpgrade {
                from: "0.1.0".into(),
                to: "0.2.0".into()
            }
        );
        assert_eq!(
            classify_upgrade(Some("0.2.0"), "0.2.0", None),
            UpgradeKind::Reinstall {
                version: "0.2.0".into()
            }
        );
        assert_eq!(
            classify_upgrade(Some("0.3.0"), "0.2.0", None),
            UpgradeKind::Downgrade {
                from: "0.3.0".into(),
                to: "0.2.0".into()
            }
        );
        assert_eq!(
            classify_upgrade(Some("0.9.0"), "1.0.0", None),
            UpgradeKind::IncompatibleMajorOrPolicy {
                from: "0.9.0".into(),
                to: "1.0.0".into(),
                reason: "跨大版本更新（v0 → v1）".into()
            }
        );
        assert_eq!(
            classify_upgrade(Some("0.1.0"), "0.3.0", Some("0.2.0")),
            UpgradeKind::IncompatibleMajorOrPolicy {
                from: "0.1.0".into(),
                to: "0.3.0".into(),
                reason: "低于新版本最低兼容版本 v0.2.0".into()
            }
        );
        assert_eq!(
            classify_upgrade(Some("nightly"), "0.3.0", None),
            UpgradeKind::IncompatibleMajorOrPolicy {
                from: "nightly".into(),
                to: "0.3.0".into(),
                reason: "版本号格式无法识别".into()
            }
        );
    }

    #[cfg(windows)]
    #[test]
    fn persist_with_retry_succeeds_after_brief_exclusive_share_lock() {
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let dir = TempDir::new().unwrap();
        let target = dir.path().join("nianova-app.exe");
        fs::write(&target, b"old-binary").unwrap();

        let (locked_tx, locked_rx) = mpsc::channel();
        let target_for_thread = target.clone();
        let locker = std::thread::spawn(move || {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&target_for_thread)
                .unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            drop(file);
        });

        locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let started = Instant::now();
        let mut tmp = NamedTempFile::new_in(dir.path()).unwrap();
        tmp.write_all(b"new-binary").unwrap();
        tmp.flush().unwrap();
        persist_with_retry(tmp, &target).expect("persist should succeed after 200ms lock release");
        let elapsed = started.elapsed();
        locker.join().unwrap();

        assert!(
            elapsed >= Duration::from_millis(150),
            "persist returned before lock release: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "persist took too long: {elapsed:?}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"new-binary");
    }

    #[cfg(windows)]
    #[test]
    fn persist_with_retry_target_directory_fails_fast() {
        use std::time::{Duration, Instant};

        let dir = TempDir::new().unwrap();
        let target_dir = dir.path().join("existing-directory");
        fs::create_dir(&target_dir).unwrap();
        fs::write(target_dir.join("sentinel.txt"), b"keep").unwrap();

        let mut tmp = NamedTempFile::new_in(dir.path()).unwrap();
        tmp.write_all(b"new-binary").unwrap();
        tmp.flush().unwrap();

        let started = Instant::now();
        let err = persist_with_retry(tmp, &target_dir)
            .expect_err("persisting a file onto an existing directory must fail");
        let elapsed = started.elapsed();

        assert!(target_dir.is_dir());
        assert_eq!(fs::read(target_dir.join("sentinel.txt")).unwrap(), b"keep");
        assert!(
            elapsed < Duration::from_secs(2),
            "target-directory error must fail fast, but took {elapsed:?} (err={err:?}, raw_os_error={:?})",
            err.raw_os_error()
        );
    }

    #[cfg(windows)]
    #[test]
    fn persist_with_retry_invalid_target_name_fails_fast() {
        use std::time::{Duration, Instant};

        let dir = TempDir::new().unwrap();
        let target = dir.path().join("bad<name>.exe");
        let mut tmp = NamedTempFile::new_in(dir.path()).unwrap();
        tmp.write_all(b"data").unwrap();
        tmp.flush().unwrap();

        let started = Instant::now();
        let err = persist_with_retry(tmp, &target).expect_err("invalid target name must fail");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(2),
            "non-retryable invalid name must fail fast, took {elapsed:?} (err={err:?})"
        );
    }
}

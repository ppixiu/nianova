//! Update state machine, background task coordination, and mode-aware apply planner.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nianova_platform::{
    InstalledScope, current_pid, is_dir_writable, requires_elevation_for_dir,
    spawn_elevated_detached,
};
use parking_lot::{Mutex, RwLock};

use crate::download::{
    DownloadProgress, build_http_client, download_asset_verified, fetch_manifest,
};
use crate::manifest::{
    DEFAULT_MANIFEST_URL, UpdateAsset, UpdateCompatibility, UpdateManifest, classify_update,
};
use crate::portable::{STAGING_DIR_NAME, extract_portable_zip_safely};
use crate::verify::{HttpsSha256Verifier, ManifestVerifier};
use crate::{Result, UpdateError};

/// Callback invoked whenever [`UpdateManager`] transitions state or updates progress.
pub type UpdateCallback = Arc<dyn Fn() + Send + Sync>;

type CheckedTsCallback = Arc<dyn Fn(i64) + Send + Sync>;

/// Storage run mode mapped cleanly without coupling `nianova-updater` to `rusqlite`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateRunMode {
    Installed,
    Portable,
    Custom,
}

/// Environment context injected by `apps/nianova-app`.
#[derive(Clone, Debug)]
pub struct UpdateTargetContext {
    pub current_version: String,
    pub mode: UpdateRunMode,
    pub exe_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub manifest_url: String,
    pub install_scope: Option<InstalledScope>,
    pub indexd_service_in_dir: bool,
}

impl UpdateTargetContext {
    pub fn updates_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("updates")
    }
}

/// Current high-level update lifecycle state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available {
        manifest: UpdateManifest,
    },
    IncompatibleAvailable {
        manifest: UpdateManifest,
        reason: String,
    },
    Downloading {
        manifest: UpdateManifest,
        downloaded: u64,
        total: u64,
    },
    ReadyToInstall {
        manifest: UpdateManifest,
        artifact_path: PathBuf,
        staging_dir: Option<PathBuf>,
    },
    Applying {
        version: String,
    },
    Error {
        message: String,
    },
}

/// Read-only snapshot published to the UI.
#[derive(Clone, Debug)]
pub struct UpdateSnapshot {
    pub current_version: String,
    pub mode: UpdateRunMode,
    pub state: UpdateState,
    pub last_checked_ts: Option<i64>,
}

/// Hand-off plan executed after `nianova-app` completes clean shutdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingUpdateApply {
    /// Installer already launched elevated via UAC and is waiting for `<current_pid>` to exit.
    AlreadyLaunched,
    /// Launch silent `--update` installer after closing storage and releasing locks.
    InstalledSilent {
        installer_path: PathBuf,
        args: Vec<String>,
    },
    /// Launch interactive GUI installer wizard (incompatible major/policy upgrade).
    InstalledGui {
        installer_path: PathBuf,
        args: Vec<String>,
    },
    /// Swap pre-staged portable files via rename-aside and relaunch `nianova-app.exe`.
    PortableStaged {
        exe_dir: PathBuf,
        staging_dir: PathBuf,
        uninstall_old_first: bool,
    },
}

struct InnerState {
    state: UpdateState,
    last_checked_ts: Option<i64>,
    skipped_version: Option<String>,
    busy: bool,
    pending_apply: Option<PendingUpdateApply>,
}

/// Thread-safe coordinator owning update checks, downloads, and apply planning.
pub struct UpdateManager {
    ctx: UpdateTargetContext,
    verifier: Arc<dyn ManifestVerifier>,
    inner: Arc<RwLock<InnerState>>,
    cancel_flag: Arc<AtomicBool>,
    callback: Mutex<Option<UpdateCallback>>,
    auto_download_flag: Arc<AtomicBool>,
    on_checked_ts: Mutex<Option<CheckedTsCallback>>,
}

impl UpdateManager {
    pub fn new(
        ctx: UpdateTargetContext,
        initial_skipped: Option<String>,
        initial_last_checked_ts: Option<i64>,
        auto_download: bool,
    ) -> Self {
        Self::with_verifier(
            ctx,
            Arc::new(HttpsSha256Verifier),
            initial_skipped,
            initial_last_checked_ts,
            auto_download,
        )
    }

    pub fn with_verifier(
        ctx: UpdateTargetContext,
        verifier: Arc<dyn ManifestVerifier>,
        initial_skipped: Option<String>,
        initial_last_checked_ts: Option<i64>,
        auto_download: bool,
    ) -> Self {
        Self {
            ctx,
            verifier,
            inner: Arc::new(RwLock::new(InnerState {
                state: UpdateState::Idle,
                last_checked_ts: initial_last_checked_ts,
                skipped_version: initial_skipped,
                busy: false,
                pending_apply: None,
            })),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            callback: Mutex::new(None),
            auto_download_flag: Arc::new(AtomicBool::new(auto_download)),
            on_checked_ts: Mutex::new(None),
        }
    }

    pub fn default_manifest_url() -> &'static str {
        DEFAULT_MANIFEST_URL
    }

    pub fn set_callback(&self, cb: UpdateCallback) {
        *self.callback.lock() = Some(cb);
    }

    pub fn set_on_checked_ts(&self, cb: CheckedTsCallback) {
        *self.on_checked_ts.lock() = Some(cb);
    }

    pub fn set_auto_download(&self, enabled: bool) {
        self.auto_download_flag.store(enabled, Ordering::Relaxed);
    }

    pub fn set_skipped_version(&self, version: Option<String>) {
        let mut inner = self.inner.write();
        inner.skipped_version = version.clone();
        if let Some(skipped) = version
            && let UpdateState::Available { manifest } = &inner.state
            && manifest.version == skipped
        {
            inner.state = UpdateState::UpToDate;
        }
        drop(inner);
        self.notify();
    }

    pub fn clear_skipped_version(&self) {
        self.inner.write().skipped_version = None;
        self.notify();
    }

    pub fn snapshot(&self) -> UpdateSnapshot {
        let inner = self.inner.read();
        UpdateSnapshot {
            current_version: self.ctx.current_version.clone(),
            mode: self.ctx.mode,
            state: inner.state.clone(),
            last_checked_ts: inner.last_checked_ts,
        }
    }

    pub fn take_pending_apply(&self) -> Option<PendingUpdateApply> {
        self.inner.write().pending_apply.take()
    }

    pub fn target_context(&self) -> &UpdateTargetContext {
        &self.ctx
    }

    pub fn cancel_download(&self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
    }

    fn notify(&self) {
        let cb = self.callback.lock().clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    /// Starts an asynchronous update check on a dedicated worker thread.
    /// When `manual == true`, `skipped_version` is ignored for this check result.
    pub fn start_check(self: &Arc<Self>, manual: bool) {
        {
            let mut inner = self.inner.write();
            if inner.busy {
                return;
            }
            inner.busy = true;
            inner.state = UpdateState::Checking;
        }
        self.notify();

        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("nianova-update-check".into())
            .spawn(move || {
                let res = me.run_check_sync();
                let checked_ts = chrono::Utc::now().timestamp();
                let mut should_auto_download = false;

                {
                    let mut inner = me.inner.write();
                    inner.busy = false;
                    match res {
                        Ok(manifest) => {
                            inner.last_checked_ts = Some(checked_ts);
                            let compat = classify_update(&me.ctx.current_version, &manifest);
                            match compat {
                                UpdateCompatibility::UpToDate | UpdateCompatibility::Downgrade => {
                                    inner.state = UpdateState::UpToDate;
                                }
                                UpdateCompatibility::CompatibleUpgrade => {
                                    let is_skipped = !manual
                                        && inner
                                            .skipped_version
                                            .as_deref()
                                            .is_some_and(|s| s == manifest.version);
                                    if is_skipped {
                                        inner.state = UpdateState::UpToDate;
                                    } else {
                                        should_auto_download = me.ctx.mode != UpdateRunMode::Custom
                                            && me.auto_download_flag.load(Ordering::Relaxed);
                                        inner.state = UpdateState::Available { manifest };
                                    }
                                }
                                UpdateCompatibility::IncompatibleUpgrade { reason } => {
                                    inner.state =
                                        UpdateState::IncompatibleAvailable { manifest, reason };
                                }
                            }
                        }
                        Err(err) => {
                            if manual {
                                inner.state = UpdateState::Error {
                                    message: err.to_string(),
                                };
                            } else {
                                tracing::debug!(error = %err, "background update check failed");
                                if matches!(inner.state, UpdateState::Checking) {
                                    inner.state = UpdateState::Idle;
                                }
                            }
                        }
                    }
                }

                if let Some(cb) = me.on_checked_ts.lock().clone()
                    && me.inner.read().last_checked_ts == Some(checked_ts)
                {
                    cb(checked_ts);
                }
                me.notify();

                if should_auto_download {
                    me.start_download();
                }
            });

        if let Err(err) = spawned {
            let mut inner = self.inner.write();
            inner.busy = false;
            inner.state = UpdateState::Error {
                message: format!("启动更新检查线程失败：{err}"),
            };
            drop(inner);
            self.notify();
        }
    }

    fn run_check_sync(&self) -> Result<UpdateManifest> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| UpdateError::Other(format!("初始化异步运行时失败：{err}")))?;
        let ua = format!("Nianova/{}", self.ctx.current_version);
        let client = build_http_client(&ua)?;
        rt.block_on(fetch_manifest(
            &client,
            &self.ctx.manifest_url,
            self.verifier.as_ref(),
        ))
    }

    /// Starts downloading the currently available update asset on a background thread.
    pub fn start_download(self: &Arc<Self>) {
        if self.ctx.mode == UpdateRunMode::Custom {
            self.inner.write().state = UpdateState::Error {
                message: "自定义数据目录模式仅支持检查更新与打开发布页".into(),
            };
            self.notify();
            return;
        }

        let (manifest, asset) = {
            let mut inner = self.inner.write();
            if inner.busy {
                return;
            }
            let manifest = match &inner.state {
                UpdateState::Available { manifest }
                | UpdateState::IncompatibleAvailable { manifest, .. } => manifest.clone(),
                _ => return,
            };
            if self.ctx.mode == UpdateRunMode::Portable && !is_dir_writable(&self.ctx.exe_dir) {
                inner.state = UpdateState::Error {
                    message: format!(
                        "便携版目录不可写，请手动下载更新包：{}",
                        self.ctx.exe_dir.display()
                    ),
                };
                drop(inner);
                self.notify();
                return;
            }
            let asset = select_asset_for_mode(&manifest, self.ctx.mode).clone();
            inner.busy = true;
            inner.state = UpdateState::Downloading {
                manifest: manifest.clone(),
                downloaded: 0,
                total: asset.size,
            };
            (manifest, asset)
        };
        self.cancel_flag.store(false, Ordering::Relaxed);
        self.notify();

        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("nianova-update-download".into())
            .spawn(move || {
                let res = me.run_download_and_stage_sync(&manifest, &asset);
                {
                    let mut inner = me.inner.write();
                    inner.busy = false;
                    match res {
                        Ok((artifact_path, staging_dir)) => {
                            inner.state = UpdateState::ReadyToInstall {
                                manifest,
                                artifact_path,
                                staging_dir,
                            };
                        }
                        Err(UpdateError::Cancelled) => {
                            inner.state = UpdateState::Available { manifest };
                        }
                        Err(err) => {
                            inner.state = UpdateState::Error {
                                message: err.to_string(),
                            };
                        }
                    }
                }
                me.notify();
            });

        if let Err(err) = spawned {
            let mut inner = self.inner.write();
            inner.busy = false;
            inner.state = UpdateState::Error {
                message: format!("启动更新下载线程失败：{err}"),
            };
            drop(inner);
            self.notify();
        }
    }

    fn run_download_and_stage_sync(
        &self,
        manifest: &UpdateManifest,
        asset: &UpdateAsset,
    ) -> Result<(PathBuf, Option<PathBuf>)> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| UpdateError::Other(format!("初始化异步运行时失败：{err}")))?;
        let ua = format!("Nianova/{}", self.ctx.current_version);
        let client = build_http_client(&ua)?;
        let cache_dir = self.ctx.updates_cache_dir();

        let artifact = rt.block_on(download_asset_verified(
            &client,
            asset,
            &cache_dir,
            &self.cancel_flag,
            |progress: DownloadProgress| {
                let mut inner = self.inner.write();
                if let UpdateState::Downloading {
                    downloaded, total, ..
                } = &mut inner.state
                {
                    *downloaded = progress.downloaded;
                    *total = progress.total;
                }
                drop(inner);
                self.notify();
            },
        ))?;

        let staging_dir = if self.ctx.mode == UpdateRunMode::Portable {
            let staging = self
                .ctx
                .exe_dir
                .join(STAGING_DIR_NAME)
                .join(&manifest.version);
            extract_portable_zip_safely(&artifact, &staging)?;
            Some(staging)
        } else {
            None
        };
        Ok((artifact, staging_dir))
    }

    /// Computes the apply plan for the currently ready update without side effects.
    pub fn build_apply_plan(
        ctx: &UpdateTargetContext,
        manifest: &UpdateManifest,
        artifact_path: &Path,
        staging_dir: Option<&Path>,
        pid: u32,
    ) -> Result<(PendingUpdateApply, bool)> {
        match ctx.mode {
            UpdateRunMode::Custom => Err(UpdateError::Apply(
                "自定义数据目录模式仅支持检查更新与打开发布页".into(),
            )),
            UpdateRunMode::Portable => {
                if !is_dir_writable(&ctx.exe_dir) {
                    return Err(UpdateError::Apply(format!(
                        "便携版目录不可写，无法应用更新：{}",
                        ctx.exe_dir.display()
                    )));
                }
                let staging = staging_dir
                    .ok_or_else(|| UpdateError::Apply("便携版更新包尚未完成解压暂存".into()))?;
                let uninstall_old_first = matches!(
                    classify_update(&ctx.current_version, manifest),
                    UpdateCompatibility::IncompatibleUpgrade { .. }
                );
                Ok((
                    PendingUpdateApply::PortableStaged {
                        exe_dir: ctx.exe_dir.clone(),
                        staging_dir: staging.to_path_buf(),
                        uninstall_old_first,
                    },
                    false,
                ))
            }
            UpdateRunMode::Installed => {
                let scope = ctx.install_scope.unwrap_or(InstalledScope::User);
                let compat = classify_update(&ctx.current_version, manifest);
                if matches!(compat, UpdateCompatibility::IncompatibleUpgrade { .. }) {
                    let args = vec![
                        "--install-dir".into(),
                        ctx.exe_dir.to_string_lossy().into_owned(),
                        "--scope".into(),
                        scope.as_str().to_owned(),
                    ];
                    return Ok((
                        PendingUpdateApply::InstalledGui {
                            installer_path: artifact_path.to_path_buf(),
                            args,
                        },
                        false,
                    ));
                }

                let mut args = vec![
                    "--silent".into(),
                    "--update".into(),
                    "--wait-pid".into(),
                    pid.to_string(),
                    "--install-dir".into(),
                    ctx.exe_dir.to_string_lossy().into_owned(),
                    "--scope".into(),
                    scope.as_str().to_owned(),
                    "--relaunch".into(),
                ];
                if ctx.indexd_service_in_dir {
                    args.push("--install-service".into());
                    args.push("--replace-existing-service".into());
                }
                let needs_elevation = requires_elevation_for_dir(&ctx.exe_dir);
                Ok((
                    PendingUpdateApply::InstalledSilent {
                        installer_path: artifact_path.to_path_buf(),
                        args,
                    },
                    needs_elevation,
                ))
            }
        }
    }

    /// Prepares the update handoff before quitting.
    ///
    /// For protected system directories (e.g. `Program Files`), UAC is requested *before* the app
    /// quits so cancelling UAC leaves Nianova running normally.
    /// Returns `Ok(true)` when the app should proceed to quit and complete handoff.
    pub fn prepare_and_request_apply(&self) -> Result<bool> {
        let (manifest, artifact_path, staging_dir) = {
            let inner = self.inner.read();
            match &inner.state {
                UpdateState::ReadyToInstall {
                    manifest,
                    artifact_path,
                    staging_dir,
                } => (manifest.clone(), artifact_path.clone(), staging_dir.clone()),
                _ => return Err(UpdateError::Apply("当前没有可安装的更新包".into())),
            }
        };

        let (plan, needs_elevation) = Self::build_apply_plan(
            &self.ctx,
            &manifest,
            &artifact_path,
            staging_dir.as_deref(),
            current_pid(),
        )?;

        if needs_elevation
            && let PendingUpdateApply::InstalledSilent {
                installer_path,
                args,
            } = &plan
        {
            let cache_dir = self.ctx.updates_cache_dir();
            let accepted = spawn_elevated_detached(installer_path, args, Some(&cache_dir))
                .map_err(|err| UpdateError::Apply(err.to_string()))?;
            if !accepted {
                return Ok(false);
            }
            let mut inner = self.inner.write();
            inner.pending_apply = Some(PendingUpdateApply::AlreadyLaunched);
            inner.state = UpdateState::Applying {
                version: manifest.version,
            };
            drop(inner);
            self.notify();
            return Ok(true);
        }

        let mut inner = self.inner.write();
        inner.pending_apply = Some(plan);
        inner.state = UpdateState::Applying {
            version: manifest.version,
        };
        drop(inner);
        self.notify();
        Ok(true)
    }

    /// Launches the downloaded installer in interactive GUI mode for incompatible upgrades.
    pub fn prepare_gui_installer(&self) -> Result<(PathBuf, Vec<String>)> {
        let inner = self.inner.read();
        let (manifest, artifact_path) = match &inner.state {
            UpdateState::ReadyToInstall {
                manifest,
                artifact_path,
                ..
            } => (manifest.clone(), artifact_path.clone()),
            _ => return Err(UpdateError::Apply("安装包尚未下载完成".into())),
        };
        drop(inner);
        let scope = self.ctx.install_scope.unwrap_or(InstalledScope::User);
        let args = vec![
            "--install-dir".into(),
            self.ctx.exe_dir.to_string_lossy().into_owned(),
            "--scope".into(),
            scope.as_str().to_owned(),
        ];
        let _ = manifest;
        Ok((artifact_path, args))
    }
}

fn select_asset_for_mode(manifest: &UpdateManifest, mode: UpdateRunMode) -> &UpdateAsset {
    match mode {
        UpdateRunMode::Portable => &manifest.assets.windows_x64_portable,
        UpdateRunMode::Installed | UpdateRunMode::Custom => &manifest.assets.windows_x64_setup,
    }
}

/// Removes leftover `.part` files and cached update packages whose version is `<= current_version`.
pub fn cleanup_stale_downloads(cache_dir: &Path, current_version: &str) {
    let updates_dir = cache_dir.join("updates");
    let Ok(entries) = fs::read_dir(&updates_dir) else {
        return;
    };
    let current = semver::Version::parse(current_version.trim_start_matches(['v', 'V'])).ok();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".part") {
            let _ = fs::remove_file(&path);
            continue;
        }
        if let Some(current_ver) = &current
            && let Some(ver_str) = extract_artifact_version(&name)
            && let Ok(ver) = semver::Version::parse(ver_str)
            && ver <= *current_ver
        {
            let _ = fs::remove_file(&path);
        }
    }
}

fn extract_artifact_version(filename: &str) -> Option<&str> {
    let rest = filename.strip_prefix("nianova-")?;
    let end = rest.find("-x64-")?;
    Some(&rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{UpdateAssets, UpdateManifest};
    use tempfile::TempDir;

    fn sample_manifest(version: &str, min_compat: Option<&str>) -> UpdateManifest {
        let sha = "a".repeat(64);
        UpdateManifest {
            schema_version: 1,
            version: version.into(),
            channel: "stable".into(),
            pub_date: "2026-12-24T12:00:00Z".into(),
            min_compatible_version: min_compat.map(str::to_owned),
            breaking_update: false,
            breaking_reason: None,
            ipc_protocol_version: 5,
            release_url: format!("https://github.com/ppixiu/nianova/releases/tag/v{version}"),
            notes_md: String::new(),
            assets: UpdateAssets {
                windows_x64_setup: UpdateAsset {
                    filename: format!("nianova-{version}-x64-setup.exe"),
                    url: format!(
                        "https://github.com/ppixiu/nianova/releases/download/v{version}/nianova-{version}-x64-setup.exe"
                    ),
                    size: 100,
                    sha256: sha.clone(),
                },
                windows_x64_portable: UpdateAsset {
                    filename: format!("nianova-{version}-x64-portable.zip"),
                    url: format!(
                        "https://github.com/ppixiu/nianova/releases/download/v{version}/nianova-{version}-x64-portable.zip"
                    ),
                    size: 100,
                    sha256: sha,
                },
            },
        }
    }

    #[test]
    fn build_apply_plan_handles_installed_service_incompatible_portable_and_custom() {
        let tmp = TempDir::new().unwrap();
        let artifact = tmp.path().join("setup.exe");
        let staging = tmp.path().join("staging");

        // Installed with NianovaIndexd in same dir always includes sync service replacement flags.
        let installed_ctx = UpdateTargetContext {
            current_version: "0.2.0".into(),
            mode: UpdateRunMode::Installed,
            exe_dir: tmp.path().to_path_buf(),
            cache_dir: tmp.path().join("cache"),
            manifest_url: DEFAULT_MANIFEST_URL.into(),
            install_scope: Some(InstalledScope::User),
            indexd_service_in_dir: true,
        };
        let (plan, _) = UpdateManager::build_apply_plan(
            &installed_ctx,
            &sample_manifest("0.2.1", None),
            &artifact,
            None,
            4321,
        )
        .unwrap();
        match plan {
            PendingUpdateApply::InstalledSilent { args, .. } => {
                assert!(args.contains(&"--silent".to_owned()));
                assert!(args.contains(&"--update".to_owned()));
                assert!(args.contains(&"--wait-pid".to_owned()));
                assert!(args.contains(&"4321".to_owned()));
                assert!(args.contains(&"--relaunch".to_owned()));
                assert!(args.contains(&"--install-service".to_owned()));
                assert!(args.contains(&"--replace-existing-service".to_owned()));
            }
            other => panic!("unexpected plan: {other:?}"),
        }

        // Without service in dir, do NOT pass --install-service.
        let mut no_svc = installed_ctx.clone();
        no_svc.indexd_service_in_dir = false;
        let (plan_no_svc, _) = UpdateManager::build_apply_plan(
            &no_svc,
            &sample_manifest("0.2.1", None),
            &artifact,
            None,
            100,
        )
        .unwrap();
        if let PendingUpdateApply::InstalledSilent { args, .. } = plan_no_svc {
            assert!(!args.contains(&"--install-service".to_owned()));
            assert!(!args.contains(&"--replace-existing-service".to_owned()));
        } else {
            panic!("expected InstalledSilent");
        }

        // Incompatible major upgrade uses GUI wizard.
        let (plan_gui, needs_elev) = UpdateManager::build_apply_plan(
            &installed_ctx,
            &sample_manifest("1.0.0", None),
            &artifact,
            None,
            100,
        )
        .unwrap();
        assert!(!needs_elev);
        assert!(matches!(plan_gui, PendingUpdateApply::InstalledGui { .. }));

        // Portable returns PortableStaged.
        let portable_ctx = UpdateTargetContext {
            mode: UpdateRunMode::Portable,
            ..installed_ctx.clone()
        };
        let (plan_port, _) = UpdateManager::build_apply_plan(
            &portable_ctx,
            &sample_manifest("0.2.1", None),
            &artifact,
            Some(&staging),
            100,
        )
        .unwrap();
        assert!(matches!(
            plan_port,
            PendingUpdateApply::PortableStaged { .. }
        ));

        // Portable breaking update sets uninstall_old_first = true.
        let mut breaking_manifest = sample_manifest("0.2.1", Some("0.2.1"));
        breaking_manifest.breaking_update = true;
        breaking_manifest.breaking_reason = Some("破坏性变更".into());
        let (plan_port_breaking, _) = UpdateManager::build_apply_plan(
            &portable_ctx,
            &breaking_manifest,
            &artifact,
            Some(&staging),
            100,
        )
        .unwrap();
        assert_eq!(
            plan_port_breaking,
            PendingUpdateApply::PortableStaged {
                exe_dir: portable_ctx.exe_dir.clone(),
                staging_dir: staging,
                uninstall_old_first: true,
            }
        );

        // Custom mode rejects apply.
        let custom_ctx = UpdateTargetContext {
            mode: UpdateRunMode::Custom,
            ..installed_ctx
        };
        assert!(
            UpdateManager::build_apply_plan(
                &custom_ctx,
                &sample_manifest("0.2.1", None),
                &artifact,
                None,
                100
            )
            .is_err()
        );
    }

    #[test]
    fn cleanup_stale_downloads_removes_part_and_old_versions_only() {
        let tmp = TempDir::new().unwrap();
        let updates = tmp.path().join("updates");
        fs::create_dir_all(&updates).unwrap();
        fs::write(updates.join("nianova-0.1.9-x64-setup.exe"), b"old").unwrap();
        fs::write(updates.join("nianova-0.2.0-x64-portable.zip"), b"cur").unwrap();
        fs::write(updates.join("nianova-0.3.0-x64-setup.exe"), b"new").unwrap();
        fs::write(updates.join("nianova-0.3.0-x64-setup.exe.part"), b"part").unwrap();

        cleanup_stale_downloads(tmp.path(), "0.2.0");
        assert!(!updates.join("nianova-0.1.9-x64-setup.exe").exists());
        assert!(!updates.join("nianova-0.2.0-x64-portable.zip").exists());
        assert!(!updates.join("nianova-0.3.0-x64-setup.exe.part").exists());
        assert!(updates.join("nianova-0.3.0-x64-setup.exe").exists());
    }
}

//! Auto-launch integration wrapping `auto-launch`.

use std::path::Path;

use auto_launch::{AutoLaunch, AutoLaunchBuilder};
use nianlai_ext_sdk::{NianlaiError, Result};

/// Manages launch-at-login registration for the current user.
pub struct AutoLaunchBackend {
    inner: AutoLaunch,
}

impl AutoLaunchBackend {
    /// Builds an auto-launch handle targeting `app_path` with `args`.
    pub fn new(app_name: &str, app_path: &Path, args: &[&str]) -> Result<Self> {
        let app_path_str = app_path.to_str().ok_or_else(|| {
            NianlaiError::InvalidInput(format!(
                "auto-launch path is not valid UTF-8: {}",
                app_path.display()
            ))
        })?;

        let mut builder = AutoLaunchBuilder::new();
        builder
            .set_app_name(app_name)
            .set_app_path(app_path_str)
            .set_args(args);

        #[cfg(target_os = "windows")]
        builder.set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser);

        let inner = builder
            .build()
            .map_err(|err| NianlaiError::Platform(format!("failed to init auto-launch: {err}")))?;
        Ok(Self { inner })
    }

    /// Returns whether launch-at-login is currently enabled.
    pub fn is_enabled(&self) -> Result<bool> {
        self.inner
            .is_enabled()
            .map_err(|err| NianlaiError::Platform(format!("failed to query auto-launch: {err}")))
    }

    /// Enables or disables launch-at-login.
    pub fn set_enabled(&self, enabled: bool) -> Result<()> {
        let res = if enabled {
            self.inner.enable()
        } else {
            self.inner.disable()
        };
        res.map_err(|err| {
            NianlaiError::Platform(format!(
                "failed to {} auto-launch: {err}",
                if enabled { "enable" } else { "disable" }
            ))
        })
    }
}

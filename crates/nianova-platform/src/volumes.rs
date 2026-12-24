//! Mounted local volume identity and path resolution.

use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VolumeIdentity {
    pub guid: String,
    pub serial: u32,
}

impl VolumeIdentity {
    pub fn key(&self) -> String {
        format!("{}:{:08x}", self.guid.to_ascii_lowercase(), self.serial)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeDescriptor {
    pub identity: VolumeIdentity,
    pub mount_paths: Vec<PathBuf>,
    pub fs_name: String,
    pub is_removable: bool,
    pub supports_usn: bool,
}

pub trait VolumeBackend: Send + Sync {
    fn volumes(&self) -> io::Result<Vec<VolumeDescriptor>>;
}

#[derive(Default)]
pub struct PlatformVolumes;

impl VolumeBackend for PlatformVolumes {
    fn volumes(&self) -> io::Result<Vec<VolumeDescriptor>> {
        #[cfg(windows)]
        return crate::windows::volumes::volumes();
        #[cfg(not(windows))]
        Ok(Vec::new())
    }
}

/// Resolves the innermost mounted volume. Relative paths never leave the mount.
pub fn bind_root(path: &Path, volumes: &[VolumeDescriptor]) -> Option<(VolumeIdentity, PathBuf)> {
    let path = normal_drive_path(path);
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let path_parts: Vec<_> = path.components().collect();
    let mut best: Option<(&VolumeIdentity, usize)> = None;
    for volume in volumes {
        for mount in &volume.mount_paths {
            let mount = normal_drive_path(mount);
            let count = mount.components().count();
            if best.is_some_and(|(_, depth)| depth >= count) || path_parts.len() < count {
                continue;
            }
            if mount
                .components()
                .zip(&path_parts)
                .all(|(a, b)| component_eq(a, *b))
            {
                best = Some((&volume.identity, count));
            }
        }
    }
    let (id, count) = best?;
    Some((id.clone(), path_parts[count..].iter().collect()))
}

pub fn normal_drive_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(Component::Prefix(prefix)) = path.components().next()
        && matches!(prefix.kind(), std::path::Prefix::VerbatimDisk(_))
        && let Some(local) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
    {
        return PathBuf::from(local);
    }
    path.to_owned()
}

fn component_eq(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    return a.as_os_str().to_string_lossy().to_lowercase()
        == b.as_os_str().to_string_lossy().to_lowercase();
    #[cfg(not(windows))]
    return a == b;
}

#[cfg(any(windows, test))]
pub(crate) fn supports_usn(fs_name: &str, journal_supported: bool) -> bool {
    fs_name.eq_ignore_ascii_case("NTFS") && journal_supported
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_probe_uses_identity_and_component_boundary() {
        let base = std::env::temp_dir().join("mounts");
        let parent = base.join("data");
        let nested = parent.join("mounted");
        let a = VolumeIdentity {
            guid: "volume-A".into(),
            serial: 1,
        };
        let b = VolumeIdentity {
            guid: "volume-B".into(),
            serial: 2,
        };
        let volumes = [
            VolumeDescriptor {
                identity: a.clone(),
                mount_paths: vec![parent.clone()],
                fs_name: "NTFS".into(),
                is_removable: false,
                supports_usn: true,
            },
            VolumeDescriptor {
                identity: b.clone(),
                mount_paths: vec![nested.clone()],
                fs_name: "exFAT".into(),
                is_removable: true,
                supports_usn: false,
            },
        ];
        assert_eq!(
            bind_root(&nested.join("docs"), &volumes),
            Some((b, PathBuf::from("docs")))
        );
        assert_eq!(bind_root(&parent, &volumes), Some((a, PathBuf::new())));
        assert!(bind_root(&base.join("database"), &volumes).is_none());
        assert!(bind_root(&parent.join("../escaped"), &volumes).is_none());
    }

    #[test]
    fn volume_probe_filesystem_fallback() {
        assert!(supports_usn("NTFS", true));
        assert!(!supports_usn("NTFS", false));
        assert!(!supports_usn("FAT32", true));
        assert!(!supports_usn("exFAT", true));
    }

    #[cfg(windows)]
    #[test]
    fn volume_probe_fixed_usb_is_removable() {
        assert!(crate::windows::volumes::is_removable(3, 7));
        assert!(!crate::windows::volumes::is_removable(3, 17));
        assert!(crate::windows::volumes::is_removable(2, 0));
    }
}

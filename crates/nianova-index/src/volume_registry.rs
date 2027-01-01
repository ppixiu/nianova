//! Resolves explicitly selected roots against the identities of mounted volumes.

use std::path::{Component, Path, PathBuf};

use nianova_platform::{VolumeDescriptor, VolumeIdentity, bind_root};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundRoot {
    pub configured_path: PathBuf,
    pub volume: Option<VolumeIdentity>,
    pub relative_path: PathBuf,
}

impl BoundRoot {
    pub fn bind(path: PathBuf, volumes: &[VolumeDescriptor]) -> Self {
        let binding = bind_root(&path, volumes);
        Self {
            configured_path: path,
            volume: binding.as_ref().map(|(id, _)| id.clone()),
            relative_path: binding.map(|(_, path)| path).unwrap_or_default(),
        }
    }

    pub fn resolve(&self, volumes: &[VolumeDescriptor]) -> Option<PathBuf> {
        let id = self.volume.as_ref()?;
        if !relative_volume_path(&self.relative_path) {
            return None;
        }
        let volume = volumes.iter().find(|v| &v.identity == id)?;
        let current_matches = bind_root(&self.configured_path, volumes)
            .is_some_and(|(actual, rel)| actual == *id && rel == self.relative_path);
        if current_matches {
            return Some(self.configured_path.clone());
        }
        volume
            .mount_paths
            .iter()
            .map(|mount| mount.join(&self.relative_path))
            .find(|path| {
                bind_root(path, volumes)
                    .is_some_and(|(actual, rel)| actual == *id && rel == self.relative_path)
            })
    }
}

pub fn relative_volume_path(path: &Path) -> bool {
    path.components()
        .all(|part| matches!(part, Component::Normal(_)))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumeDelta {
    pub online_roots: Vec<PathBuf>,
    pub offline_roots: Vec<PathBuf>,
    pub replaced_roots: Vec<PathBuf>,
    pub changed: bool,
    pub epoch: u64,
}

#[derive(Default)]
pub struct VolumeRegistry {
    roots: Vec<BoundRoot>,
    online: Vec<(PathBuf, VolumeIdentity)>,
    offline: Vec<PathBuf>,
    epoch: u64,
}

impl VolumeRegistry {
    pub fn replace(&mut self, roots: Vec<BoundRoot>) {
        self.roots = roots;
    }

    pub fn roots(&self) -> &[BoundRoot] {
        &self.roots
    }

    pub fn reconcile(&mut self, volumes: &[VolumeDescriptor]) -> VolumeDelta {
        let mut online = Vec::new();
        let mut offline = Vec::new();
        for root in &self.roots {
            if let Some(path) = root.resolve(volumes) {
                online.push((path, root.volume.clone().expect("resolved bound volume")));
            } else {
                offline.push(root.configured_path.clone());
            }
        }
        let replaced_roots = online
            .iter()
            .filter_map(|(path, identity)| {
                let key = crate::engine::normalize_root_key(path);
                self.online
                    .iter()
                    .any(|(old, old_id)| {
                        old_id != identity && crate::engine::normalize_root_key(old) == key
                    })
                    .then(|| path.clone())
            })
            .collect();
        let changed = self.online != online || self.offline != offline;
        if changed {
            self.epoch = self.epoch.wrapping_add(1);
            self.online = online;
            self.offline = offline;
        }
        VolumeDelta {
            online_roots: self.online.iter().map(|(path, _)| path.clone()).collect(),
            offline_roots: self.offline.clone(),
            replaced_roots,
            changed,
            epoch: self.epoch,
        }
    }

    pub fn offline_count(&self) -> usize {
        self.offline.len()
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(guid: &str, serial: u32, mount: PathBuf) -> VolumeDescriptor {
        VolumeDescriptor {
            identity: VolumeIdentity {
                guid: guid.to_owned(),
                serial,
            },
            mount_paths: vec![mount],
            fs_name: "exFAT".into(),
            is_removable: true,
            supports_usn: false,
            incurs_seek_penalty: None,
        }
    }

    #[test]
    fn volume_lifecycle_rebind_and_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let e = tmp.path().join("e");
        let f = tmp.path().join("f");
        let a = volume("A", 1, e.clone());
        let b = volume("B", 2, e.clone());
        let mut registry = VolumeRegistry::default();
        registry.replace(vec![BoundRoot {
            configured_path: e.join("docs"),
            volume: Some(a.identity.clone()),
            relative_path: PathBuf::from("docs"),
        }]);
        assert_eq!(registry.reconcile(&[a]).online_roots, vec![e.join("docs")]);
        let offline = registry.reconcile(&[]);
        assert!(offline.online_roots.is_empty());
        assert_eq!(offline.offline_roots.len(), 1);
        assert!(registry.reconcile(&[b]).online_roots.is_empty());
        assert_eq!(
            registry
                .reconcile(&[volume("A", 1, f.clone())])
                .online_roots,
            vec![f.join("docs")]
        );
    }

    #[test]
    fn volume_explicit_replacement_retires_coverage_at_same_path() {
        let path = std::env::temp_dir().join("mounted");
        let a = volume("A", 1, path.clone());
        let b = volume("B", 2, path.clone());
        let mut registry = VolumeRegistry::default();
        registry.replace(vec![BoundRoot::bind(
            path.clone(),
            std::slice::from_ref(&a),
        )]);
        registry.reconcile(&[a]);
        registry.replace(vec![BoundRoot::bind(
            path.clone(),
            std::slice::from_ref(&b),
        )]);
        let replaced = registry.reconcile(&[b]);
        assert_eq!(replaced.online_roots, vec![path.clone()]);
        assert_eq!(replaced.replaced_roots, vec![path]);
    }

    #[test]
    fn volume_offline_legacy_root_stays_unbound() {
        let dir = std::env::temp_dir().join("unbound");
        let mut registry = VolumeRegistry::default();
        registry.replace(vec![BoundRoot {
            configured_path: dir.clone(),
            volume: None,
            relative_path: PathBuf::new(),
        }]);
        assert!(
            registry
                .reconcile(&[volume("unfamiliar", 2, dir)])
                .online_roots
                .is_empty()
        );
    }

    #[test]
    fn volume_rebind_preserves_absolute_exclusion() {
        let old = std::env::temp_dir().join("old-mount");
        let next = std::env::temp_dir().join("next-mount");
        let volume = volume("A", 1, next.clone());
        let binding = BoundRoot {
            configured_path: old.join("docs/private"),
            volume: Some(volume.identity.clone()),
            relative_path: PathBuf::from("docs/private"),
        };
        assert_eq!(binding.resolve(&[volume]), Some(next.join("docs/private")));
    }
}

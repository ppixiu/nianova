//! Computes scan coverage changes without touching the filesystem.

use std::path::{Path, PathBuf};

use crate::engine::{dedup_roots, is_same_or_descendant, normalize_root_key};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRegion {
    pub root: PathBuf,
    pub skip_subtrees: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootDelta {
    pub roots: Vec<PathBuf>,
    pub scan: Vec<ScanRegion>,
    pub changed: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RootChangeOutcome {
    pub changed: bool,
    pub scheduled_regions: usize,
    pub pending: bool,
}

impl RootDelta {
    pub fn retains(&self, path: &Path) -> bool {
        let key = normalize_root_key(path);
        self.roots
            .iter()
            .any(|root| is_same_or_descendant(&key, &normalize_root_key(root)))
    }
}

pub fn plan_root_change(old: &[PathBuf], new: &[PathBuf]) -> RootDelta {
    let old = dedup_roots(old.to_vec());
    let roots = dedup_roots(new.to_vec());
    let old_keys: Vec<_> = old.iter().map(|p| normalize_root_key(p)).collect();
    let keys: Vec<_> = roots.iter().map(|p| normalize_root_key(p)).collect();
    let changed = keys.len() != old_keys.len() || keys.iter().any(|key| !old_keys.contains(key));
    let scan = roots
        .iter()
        .zip(&keys)
        .filter_map(|(root, key)| {
            if old_keys.iter().any(|old| is_same_or_descendant(key, old)) {
                return None;
            }
            let skip_subtrees = old
                .iter()
                .zip(&old_keys)
                .filter(|(_, old)| is_same_or_descendant(old, key))
                .map(|(path, _)| path.clone())
                .collect();
            Some(ScanRegion {
                root: root.clone(),
                skip_subtrees,
            })
        })
        .collect();
    RootDelta {
        roots,
        scan,
        changed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn root_delta_case_only_is_noop() {
        let old = [PathBuf::from(r"C:\work\docs")];
        let new = [PathBuf::from(r"c:/WORK/docs/")];
        assert!(!plan_root_change(&old, &new).changed);
    }

    #[test]
    fn root_delta_parent_and_boundary() {
        let work = std::env::temp_dir().join("work");
        let old = vec![work.join("a")];
        let new = vec![work.clone(), work.join("b")];
        let delta = plan_root_change(&old, &new);
        assert_eq!(delta.roots, vec![work.clone()]);
        assert_eq!(delta.scan.len(), 1);
        assert_eq!(delta.scan[0].skip_subtrees, old);
        assert!(delta.retains(&work.join("a/keep.txt")));
        assert!(!delta.retains(Path::new(
            &work.with_file_name("workspace").join("wrong.txt")
        )));
        let reverse = plan_root_change(&new, &old);
        assert!(reverse.scan.is_empty());
        assert!(!reverse.retains(&work.join("b/remove.txt")));
        assert!(plan_root_change(&new, &[]).scan.is_empty());
        assert!(!plan_root_change(&new, &[]).retains(&work));
    }
}

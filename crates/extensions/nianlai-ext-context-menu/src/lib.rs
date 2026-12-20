//! Official advanced context-menu capability gate and built-in path actions.

use std::path::Path;
use std::sync::Arc;

use nianlai_ext_sdk::{
    ActionGroup, CommandContribution, CommandHandler, ContextActionContribution, EXT_API_VERSION,
    ExtensionHost, ExtensionKind, ExtensionManifest, FilePredicate, HostCapability, HostClipboard,
    HostNotifier, NianlaiError, NianlaiExtension, Permission, Result,
};

pub const EXT_CONTEXT_MENU_ID: &str = "official.context-menu";
pub const CMD_COPY_NAME: &str = "official.context-menu.copy_name";
pub const CMD_COPY_PARENT_DIR: &str = "official.context-menu.copy_parent_dir";
pub const CMD_COPY_QUOTED_PATH: &str = "official.context-menu.copy_quoted_path";

const SOURCE_LABEL: &str = "右键菜单";

#[derive(Clone, Copy)]
enum PathActionKind {
    Name,
    ParentDir,
    QuotedPath,
}

impl PathActionKind {
    fn transform(self, raw_path: &str) -> String {
        match self {
            Self::Name => Path::new(raw_path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| raw_path.to_owned()),
            Self::ParentDir => Path::new(raw_path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| raw_path.to_owned()),
            Self::QuotedPath => {
                if raw_path.contains('"') {
                    format!("\"{}\"", raw_path.replace('"', "\\\""))
                } else {
                    format!("\"{raw_path}\"")
                }
            }
        }
    }
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars || max_chars < 3 {
        return text.to_owned();
    }
    let keep = max_chars - 1;
    let head = keep / 2;
    let tail = keep - head;
    let mut out = String::with_capacity(max_chars * 4);
    for ch in text.chars().take(head) {
        out.push(ch);
    }
    out.push('…');
    for ch in text.chars().skip(total - tail) {
        out.push(ch);
    }
    out
}

struct CopyPathActionHandler {
    kind: PathActionKind,
    clipboard: Arc<dyn HostClipboard>,
    notifier: Arc<dyn HostNotifier>,
}

impl CommandHandler for CopyPathActionHandler {
    fn execute(&self, payload: Option<&str>) -> Result<()> {
        let Some(raw_path) = payload.filter(|s| !s.is_empty()) else {
            return Err(NianlaiError::InvalidInput(
                "missing file path payload for context-menu action".into(),
            ));
        };
        let value = self.kind.transform(raw_path);
        self.clipboard.write_text(&value)?;
        self.notifier
            .notify(&format!("已复制：{}", truncate_label(&value, 48)));
        Ok(())
    }
}

/// Gate extension controlling the Advanced section of the file context menu.
///
/// Disabling this module hides **all** `ActionGroup::Advanced` entries across
/// every extension while leaving Core file actions and preview unaffected.
pub struct ContextMenuExtension {
    manifest: ExtensionManifest,
}

impl Default for ContextMenuExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl ContextMenuExtension {
    pub fn new() -> Self {
        Self {
            manifest: ExtensionManifest {
                id: EXT_CONTEXT_MENU_ID.into(),
                display_name: "右键高级菜单".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: EXT_API_VERSION,
                kind: ExtensionKind::OfficialExtension,
                description:
                    "启用文件右键菜单下段高级操作区，并提供复制文件名、所在目录、带引号路径动作；置顶与排序请在「设置 → 功能 → 右键菜单」中配置。".into(),
                icon_key: Some("menu".into()),
                permissions: vec![Permission::FileOps, Permission::ClipboardWrite],
                can_disable: true,
                default_enabled: true,
            },
        }
    }
}

impl NianlaiExtension for ContextMenuExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        host.claim_capability(HostCapability::AdvancedContextMenu)?;
        let clipboard = host.clipboard()?;
        let notifier = host.notifier();

        let actions = [
            (
                CMD_COPY_NAME,
                "复制文件名",
                "仅复制选中文件或文件夹的名称",
                PathActionKind::Name,
                10,
            ),
            (
                CMD_COPY_PARENT_DIR,
                "复制所在目录",
                "复制选中项目所在的父目录路径",
                PathActionKind::ParentDir,
                20,
            ),
            (
                CMD_COPY_QUOTED_PATH,
                "复制带引号路径",
                "以双引号包裹完整路径，便于粘贴至命令行",
                PathActionKind::QuotedPath,
                30,
            ),
        ];

        for (id, label, description, kind, order) in actions {
            host.register_command(CommandContribution {
                id: id.into(),
                title: label.into(),
                description: description.into(),
                handler: Arc::new(CopyPathActionHandler {
                    kind,
                    clipboard: Arc::clone(&clipboard),
                    notifier: Arc::clone(&notifier),
                }),
            })?;
            host.register_context_action(ContextActionContribution {
                id: id.into(),
                command_id: id.into(),
                label: label.into(),
                group: ActionGroup::Advanced,
                source_name: SOURCE_LABEL.into(),
                predicate: FilePredicate::Any,
                order,
            })?;
        }

        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;

    use nianlai_core::{CoreExtension, EventBus, ExtensionManager};
    use nianlai_ext_sdk::{ContextActionSort, ContextMenuPolicy, FileCategory, FileEntry};
    use nianlai_store::{AppDataPaths, AppStorage, RunMode, SqliteAppStorage, StorageScope};
    use tempfile::TempDir;

    use super::*;

    #[derive(Default)]
    struct RecordingClipboard(Arc<Mutex<Vec<String>>>);

    impl HostClipboard for RecordingClipboard {
        fn write_text(&self, text: &str) -> Result<()> {
            self.0.lock().unwrap().push(text.to_owned());
            Ok(())
        }
    }

    struct ExternalActionExtension {
        manifest: ExtensionManifest,
    }

    impl NianlaiExtension for ExternalActionExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            host.register_context_action(ContextActionContribution {
                id: "official.other.action".into(),
                command_id: "official.other.action".into(),
                label: "外部高级操作".into(),
                group: ActionGroup::Advanced,
                source_name: "外部扩展".into(),
                predicate: FilePredicate::Any,
                order: 5,
            })
        }

        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

    fn sample_entry(path: &str) -> FileEntry {
        let p = Path::new(path);
        FileEntry {
            id: 1,
            name: p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path: path.to_owned(),
            parent_dir: p
                .parent()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            extension: p
                .extension()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            category: FileCategory::Document,
            size_bytes: 100,
            modified_ts: 0,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        }
    }

    #[test]
    fn context_menu_actions_copy_expected_values_and_gate_all_advanced_items() {
        let dir = TempDir::new().unwrap();
        let storage = Arc::new(
            SqliteAppStorage::open(AppDataPaths {
                mode: RunMode::Custom,
                scope: StorageScope::User,
                root: dir.path().to_path_buf(),
            })
            .unwrap(),
        );
        let copied = Arc::new(Mutex::new(Vec::new()));
        let mut mgr = ExtensionManager::with_clipboard(
            Arc::clone(&storage) as Arc<dyn AppStorage>,
            EventBus::new(),
            Arc::new(RecordingClipboard(Arc::clone(&copied))),
        );
        mgr.register(Box::new(CoreExtension::new())).unwrap();
        mgr.register(Box::new(ContextMenuExtension::new())).unwrap();
        mgr.register(Box::new(ExternalActionExtension {
            manifest: ExtensionManifest {
                id: "official.other".into(),
                display_name: "外部扩展".into(),
                version: "0.1.0".into(),
                api_version: EXT_API_VERSION,
                kind: ExtensionKind::OfficialExtension,
                description: "test".into(),
                icon_key: None,
                permissions: vec![],
                can_disable: true,
                default_enabled: true,
            },
        }))
        .unwrap();
        mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

        let file = dir.path().join("report 2026.txt");
        let path_str = file.to_string_lossy().into_owned();
        let entry = sample_entry(&path_str);

        let (core, pinned, grouped) = mgr.resolved_context_actions_for(&entry);
        assert_eq!(core.len(), 5);
        assert!(pinned.is_empty());
        assert_eq!(grouped.len(), 4);
        assert_eq!(grouped[0].extension_id, EXT_CONTEXT_MENU_ID);

        // Host policy pins actions to the top and controls intra-plugin sorting.
        mgr.set_context_menu_policy(ContextMenuPolicy {
            pinned_action_ids: vec![CMD_COPY_QUOTED_PATH.into()],
            sort_mode: ContextActionSort::Label,
        });
        let (_, pinned, grouped) = mgr.resolved_context_actions_for(&entry);
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].action.id, CMD_COPY_QUOTED_PATH);
        assert!(pinned[0].pinned);
        assert_eq!(grouped.len(), 3);
        assert!(grouped.iter().all(|item| !item.pinned));
        let own_labels: Vec<&str> = grouped
            .iter()
            .filter(|item| item.extension_id == EXT_CONTEXT_MENU_ID)
            .map(|item| item.action.label.as_str())
            .collect();
        let mut sorted_labels = own_labels.clone();
        sorted_labels.sort();
        assert_eq!(own_labels, sorted_labels);

        mgr.execute_command(CMD_COPY_NAME, Some(&path_str)).unwrap();
        mgr.execute_command(CMD_COPY_PARENT_DIR, Some(&path_str))
            .unwrap();
        mgr.execute_command(CMD_COPY_QUOTED_PATH, Some(&path_str))
            .unwrap();
        assert_eq!(
            *copied.lock().unwrap(),
            vec![
                "report 2026.txt".to_owned(),
                dir.path().to_string_lossy().into_owned(),
                format!("\"{path_str}\""),
            ]
        );

        // Disabling context-menu hides ALL advanced actions (including pinned and external ones).
        mgr.set_enabled(EXT_CONTEXT_MENU_ID, false).unwrap();
        let (core, pinned, grouped) = mgr.resolved_context_actions_for(&entry);
        assert_eq!(core.len(), 5);
        assert!(pinned.is_empty());
        assert!(grouped.is_empty());

        // Re-enabling restores all advanced actions cleanly with host policy intact.
        mgr.set_enabled(EXT_CONTEXT_MENU_ID, true).unwrap();
        let (_, pinned, grouped) = mgr.resolved_context_actions_for(&entry);
        assert_eq!(pinned.len(), 1);
        assert_eq!(grouped.len(), 3);
    }

    #[test]
    fn path_transforms_handle_drive_roots_and_quotes() {
        assert_eq!(
            PathActionKind::Name.transform(r"D:\"),
            r"D:\"
        );
        assert_eq!(
            PathActionKind::ParentDir.transform(r"D:\"),
            r"D:\"
        );
        assert_eq!(
            PathActionKind::QuotedPath.transform(r#"C:\dir\a "b".txt"#),
            r#""C:\dir\a \"b\".txt""#
        );
    }
}

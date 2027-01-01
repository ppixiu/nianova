//! Built-in core extension descriptor, well-known IDs, and core context actions.

use std::sync::Arc;

use nianova_ext_sdk::{
    ActionGroup, CommandContribution, CommandHandler, ContextActionContribution, EXT_API_VERSION,
    ExtensionHost, ExtensionKind, ExtensionManifest, FilePredicate, HotkeyContribution,
    NianovaExtension, Permission, Result,
};

use crate::settings::default_quick_search_hotkey;

pub const EXT_CORE_ID: &str = "core.search";

pub const CMD_SEARCH_TOGGLE: &str = "core.search.toggle";
pub const CMD_SEARCH_FULL: &str = "core.search.full";
pub const CMD_SETTINGS_OPEN: &str = "core.settings.open";
pub const CMD_APP_QUIT: &str = "core.app.quit";
pub const CMD_FILE_OPEN: &str = "core.file.open";
pub const CMD_FILE_RUN_AS_ADMIN: &str = "core.file.run_as_admin";
pub const CMD_FILE_REVEAL: &str = "core.file.reveal";
pub const CMD_FILE_COPY_PATH: &str = "core.file.copy_path";
pub const CMD_FILE_RENAME: &str = "core.file.rename";
pub const CMD_FILE_DELETE: &str = "core.file.delete";

/// Callback invoked when any core command executes.
pub type CoreCommandCallback = Arc<dyn Fn(&str, Option<&str>) -> Result<()> + Send + Sync>;

/// Returns the always-available Core file context-menu actions (6 for executables/shortcuts, 5 otherwise).
pub fn core_context_actions() -> Vec<ContextActionContribution> {
    let mut actions: Vec<_> = [
        (CMD_FILE_OPEN, "打开", 10),
        (CMD_FILE_REVEAL, "打开所在位置", 20),
        (CMD_FILE_COPY_PATH, "复制路径", 30),
        (CMD_FILE_RENAME, "重命名", 40),
        (CMD_FILE_DELETE, "删除", 50),
    ]
    .into_iter()
    .map(|(id, label, order)| ContextActionContribution {
        id: id.into(),
        command_id: id.into(),
        label: label.into(),
        group: ActionGroup::Core,
        source_name: "核心".into(),
        predicate: FilePredicate::Any,
        order,
    })
    .collect();
    actions.push(ContextActionContribution {
        id: CMD_FILE_RUN_AS_ADMIN.into(),
        command_id: CMD_FILE_RUN_AS_ADMIN.into(),
        label: "以管理员身份运行".into(),
        group: ActionGroup::Core,
        source_name: "核心".into(),
        predicate: FilePredicate::Extensions(vec!["exe".into(), "lnk".into()]),
        order: 15,
    });
    actions
}

struct DelegatingCommandHandler {
    command_id: &'static str,
    callback: Option<CoreCommandCallback>,
}

impl CommandHandler for DelegatingCommandHandler {
    fn execute(&self, payload: Option<&str>) -> Result<()> {
        match &self.callback {
            Some(cb) => cb(self.command_id, payload),
            None => Ok(()),
        }
    }
}

/// Non-disableable core module registering search, app, and basic file commands.
pub struct CoreExtension {
    manifest: ExtensionManifest,
    handler: Option<CoreCommandCallback>,
}

impl Default for CoreExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreExtension {
    /// Creates a core extension whose commands default to no-op stubs.
    pub fn new() -> Self {
        Self::build(None)
    }

    /// Creates a core extension that delegates command execution to `handler`.
    pub fn with_handler(handler: CoreCommandCallback) -> Self {
        Self::build(Some(handler))
    }

    fn build(handler: Option<CoreCommandCallback>) -> Self {
        Self {
            manifest: ExtensionManifest {
                id: EXT_CORE_ID.into(),
                display_name: "核心搜索".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: EXT_API_VERSION,
                kind: ExtensionKind::Core,
                description: "文件与应用快速搜索、基础文件操作和全局唤起快捷键。".into(),
                icon_key: Some("search".into()),
                permissions: vec![
                    Permission::FileIndex,
                    Permission::FileOps,
                    Permission::GlobalHotkey,
                    Permission::AutoLaunch,
                    Permission::Storage,
                ],
                can_disable: false,
                default_enabled: true,
            },
            handler,
        }
    }
}

impl NianovaExtension for CoreExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        let commands = [
            (CMD_SEARCH_TOGGLE, "切换快速搜索", "显示或隐藏快速搜索窗口"),
            (CMD_SEARCH_FULL, "打开完整搜索", "展开完整搜索视图"),
            (CMD_SETTINGS_OPEN, "打开设置", "打开应用设置窗口"),
            (CMD_APP_QUIT, "退出 Nianova", "退出应用程序"),
            (CMD_FILE_OPEN, "打开", "使用默认程序打开所选项目"),
            (
                CMD_FILE_RUN_AS_ADMIN,
                "以管理员身份运行",
                "以管理员权限运行可执行程序或快捷方式",
            ),
            (
                CMD_FILE_REVEAL,
                "打开所在位置",
                "在文件管理器中定位所选项目",
            ),
            (CMD_FILE_COPY_PATH, "复制路径", "复制所选项目的完整路径"),
            (CMD_FILE_RENAME, "重命名", "重命名所选项目"),
            (CMD_FILE_DELETE, "删除", "删除所选项目或移至回收站"),
        ];

        for (id, title, description) in commands {
            host.register_command(CommandContribution {
                id: id.into(),
                title: title.into(),
                description: description.into(),
                handler: Arc::new(DelegatingCommandHandler {
                    command_id: id,
                    callback: self.handler.clone(),
                }),
            })?;
        }

        host.register_hotkey(HotkeyContribution {
            id: CMD_SEARCH_TOGGLE.into(),
            command_id: CMD_SEARCH_TOGGLE.into(),
            default_hotkey: default_quick_search_hotkey(),
            description: "唤起或隐藏快速搜索".into(),
        })?;

        for action in core_context_actions() {
            host.register_context_action(action)?;
        }

        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

//! Phase B2 acceptance tests for the official Windows system settings extension.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nianova_ext_sdk::{
    BlobRef, CommandContribution, ContextActionContribution, EXT_API_VERSION, ExtBlobBucket,
    ExtensionHost, ExtensionKind, ExtensionStorage, FileCategory, HostCapability, HostClipboard,
    HostFileReader, HostNotifier, HostShellLauncher, HostThumbnailProvider, HotkeyContribution,
    InstalledBrowserInfo, NianovaError, NianovaExtension, Permission, PreviewProvider, Result,
    SearchProvider, SearchQuery, SearchResultItem, SearchResultPlacement, SettingField,
    TrayEntryContribution,
};
use nianova_ext_win_settings::{
    CMD_WIN_SETTINGS_COPY, CMD_WIN_SETTINGS_OPEN, EXT_WIN_SETTINGS_ID,
    SEARCH_PROVIDER_WIN_SETTINGS_ID, ShellTargetPayload, WinSettingsExtension,
};

#[derive(Default)]
struct MemStorage {
    values: Mutex<HashMap<String, serde_json::Value>>,
}

impl ExtensionStorage for MemStorage {
    fn get_setting_json(&self, key: &str) -> Result<Option<serde_json::Value>> {
        Ok(self.values.lock().unwrap().get(key).cloned())
    }
    fn set_setting_json(&self, key: &str, value: serde_json::Value) -> Result<()> {
        self.values.lock().unwrap().insert(key.to_owned(), value);
        Ok(())
    }
    fn remove_setting(&self, key: &str) -> Result<()> {
        self.values.lock().unwrap().remove(key);
        Ok(())
    }
    fn put_blob(&self, _bucket: ExtBlobBucket, _key: &str, _bytes: &[u8]) -> Result<BlobRef> {
        unimplemented!("unused")
    }
    fn get_blob(&self, _blob: &BlobRef) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn delete_blob(&self, _blob: &BlobRef) -> Result<()> {
        Ok(())
    }
}

struct RecordingClipboard {
    written: Mutex<Vec<String>>,
}
impl HostClipboard for RecordingClipboard {
    fn write_text(&self, text: &str) -> Result<()> {
        self.written.lock().unwrap().push(text.to_owned());
        Ok(())
    }
}

struct NullNotifier;
impl HostNotifier for NullNotifier {
    fn notify(&self, _message: &str) {}
}

struct RecordingShellLauncher {
    open_calls: Mutex<Vec<(String, Option<String>, bool)>>,
    probed: Mutex<Vec<String>>,
    missing_tools: Vec<&'static str>,
}

impl RecordingShellLauncher {
    fn new(missing: Vec<&'static str>) -> Self {
        Self {
            open_calls: Mutex::new(Vec::new()),
            probed: Mutex::new(Vec::new()),
            missing_tools: missing,
        }
    }
}

impl HostShellLauncher for RecordingShellLauncher {
    fn open_shell_target(
        &self,
        target: &str,
        args: Option<&str>,
        run_as_admin: bool,
    ) -> Result<()> {
        self.open_calls.lock().unwrap().push((
            target.to_owned(),
            args.map(str::to_owned),
            run_as_admin,
        ));
        Ok(())
    }
    fn open_url(&self, _url: &str, _browser_exe: Option<&str>) -> Result<()> {
        Ok(())
    }
    fn list_browsers(&self) -> Vec<InstalledBrowserInfo> {
        Vec::new()
    }
    fn system_tool_exists(&self, rel_name: &str) -> bool {
        self.probed.lock().unwrap().push(rel_name.to_owned());
        !self.missing_tools.contains(&rel_name)
    }
}

struct MockHost {
    id: String,
    storage: MemStorage,
    launcher: Option<Arc<dyn HostShellLauncher>>,
    clipboard: Arc<dyn HostClipboard>,
    commands: Vec<CommandContribution>,
    providers: Vec<Arc<dyn SearchProvider>>,
}

impl MockHost {
    fn new(launcher: Option<Arc<dyn HostShellLauncher>>) -> Self {
        Self {
            id: EXT_WIN_SETTINGS_ID.into(),
            storage: MemStorage::default(),
            launcher,
            clipboard: Arc::new(RecordingClipboard {
                written: Mutex::new(Vec::new()),
            }),
            commands: Vec::new(),
            providers: Vec::new(),
        }
    }

    fn clear_registries(&mut self) {
        self.commands.clear();
        self.providers.clear();
    }

    fn find_command(&self, id: &str) -> Arc<dyn nianova_ext_sdk::CommandHandler> {
        self.commands
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("command {id} not registered"))
            .handler
            .clone()
    }

    fn provider(&self) -> Arc<dyn SearchProvider> {
        assert_eq!(
            self.providers.len(),
            1,
            "expected exactly one search provider"
        );
        assert_eq!(self.providers[0].id(), SEARCH_PROVIDER_WIN_SETTINGS_ID);
        Arc::clone(&self.providers[0])
    }

    fn query(&self, text: &str) -> Vec<SearchResultItem> {
        self.provider().query(&SearchQuery {
            text: text.to_owned(),
            category: FileCategory::All,
            limit: 20,
        })
    }
}

impl ExtensionHost for MockHost {
    fn extension_id(&self) -> &str {
        &self.id
    }
    fn register_command(&mut self, contribution: CommandContribution) -> Result<()> {
        self.commands.push(contribution);
        Ok(())
    }
    fn register_hotkey(&mut self, _contribution: HotkeyContribution) -> Result<()> {
        Ok(())
    }
    fn register_search_provider(&mut self, provider: Arc<dyn SearchProvider>) -> Result<()> {
        self.providers.push(provider);
        Ok(())
    }
    fn register_context_action(&mut self, _contribution: ContextActionContribution) -> Result<()> {
        Ok(())
    }
    fn register_preview_provider(&mut self, _provider: Arc<dyn PreviewProvider>) -> Result<()> {
        Ok(())
    }
    fn register_tray_entry(&mut self, _contribution: TrayEntryContribution) -> Result<()> {
        Ok(())
    }
    fn register_settings_schema(&mut self, _fields: Vec<SettingField>) -> Result<()> {
        Ok(())
    }
    fn claim_capability(&mut self, _capability: HostCapability) -> Result<()> {
        Ok(())
    }
    fn storage(&self) -> &dyn ExtensionStorage {
        &self.storage
    }
    fn clipboard(&self) -> Result<Arc<dyn HostClipboard>> {
        Ok(Arc::clone(&self.clipboard))
    }
    fn file_reader(&self) -> Result<Arc<dyn HostFileReader>> {
        Err(NianovaError::Platform("unused".into()))
    }
    fn thumbnail_provider(&self) -> Result<Arc<dyn HostThumbnailProvider>> {
        Err(NianovaError::Platform("unused".into()))
    }
    fn shell_launcher(&self) -> Result<Arc<dyn HostShellLauncher>> {
        self.launcher
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| NianovaError::Platform("no launcher".into()))
    }
    fn notifier(&self) -> Arc<dyn HostNotifier> {
        Arc::new(NullNotifier)
    }
    fn emit_command(&self, _command_id: &str, _payload: Option<&str>) -> Result<()> {
        Ok(())
    }
}

fn decode_target(item_payload: &Option<String>) -> ShellTargetPayload {
    serde_json::from_str(item_payload.as_deref().expect("payload present")).unwrap()
}

#[test]
fn win_settings_manifest_permissions_and_ranked_search_hits() {
    let ext = WinSettingsExtension::new();
    let m = ext.manifest();
    assert_eq!(m.id, EXT_WIN_SETTINGS_ID);
    assert_eq!(m.api_version, EXT_API_VERSION);
    assert_eq!(m.kind, ExtensionKind::OfficialExtension);
    assert!(m.default_enabled && m.can_disable);
    assert!(m.permissions.contains(&Permission::FileOps));

    let launcher = Arc::new(RecordingShellLauncher::new(Vec::new()));
    let mut host = MockHost::new(Some(launcher));
    ext.activate(&mut host).unwrap();

    for q in [
        "环境变量",
        "编辑系统环境变量",
        "path",
        "env",
        "hjbl",
        "huanjingbianliang",
        "注册表",
        "蓝牙",
        "代理",
        "声音",
        "设备管理器",
    ] {
        let items = host.query(q);
        assert!(
            !items.is_empty(),
            "query {q:?} must hit at least one setting"
        );
        for it in &items {
            assert!(
                (2_000..=10_000).contains(&it.score),
                "{q}: score {} out of 2_000..=10_000 for {it:?}",
                it.score
            );
            assert_eq!(
                it.placement,
                Some(SearchResultPlacement::Ranked),
                "{q}: placement must be Ranked"
            );
            assert_eq!(it.command_id.as_deref(), Some(CMD_WIN_SETTINGS_OPEN));
        }
    }

    // Multi-token queries also respect Ranked placement and score bounds.
    let multi = host.query("环境 变量");
    assert!(!multi.is_empty());
    assert!(multi.iter().all(|i| (2_000..=10_000).contains(&i.score)
        && i.placement == Some(SearchResultPlacement::Ranked)));
}

#[test]
fn win_settings_secondary_actions_route_open_admin_and_copy() {
    let ext = WinSettingsExtension::new();
    let launcher = Arc::new(RecordingShellLauncher::new(Vec::new()));
    let mut host = MockHost::new(Some(launcher.clone()));
    ext.activate(&mut host).unwrap();

    // Plain ms-settings: item -> open + copy URI (no admin action).
    let bt_items = host.query("蓝牙");
    let bt = bt_items
        .iter()
        .find(|it| {
            let t = decode_target(&it.payload).target;
            t.starts_with("ms-settings:bluetooth")
        })
        .unwrap_or_else(|| panic!("bluetooth ms-settings item expected: {bt_items:?}"));
    let labels: Vec<&str> = bt
        .secondary_actions
        .iter()
        .map(|a| a.label.as_str())
        .collect();
    assert_eq!(labels.len(), 2, "plain ms-settings: actions: {labels:?}");
    assert_eq!(labels[0], "打开");
    assert_eq!(labels[1], "复制 URI");

    // Elevatable tool (gpedit.msc / devmgmt.msc / env.system) -> open + run as admin + copy command.
    let gp_items = host.query("gpedit");
    let gp = gp_items
        .iter()
        .find(|it| decode_target(&it.payload).target == "gpedit.msc")
        .expect("gpedit.msc item present");
    let labels: Vec<&str> = gp
        .secondary_actions
        .iter()
        .map(|a| a.label.as_str())
        .collect();
    assert_eq!(labels.len(), 3, "elevatable tool actions: {labels:?}");
    assert_eq!(labels, vec!["打开", "以管理员身份运行", "复制命令"]);

    // Execute default item command (open without elevation).
    host.find_command(bt.command_id.as_deref().unwrap())
        .execute(bt.payload.as_deref())
        .unwrap();
    // Execute secondary open & admin on gpedit.
    host.find_command(gp.secondary_actions[0].command_id.as_str())
        .execute(gp.secondary_actions[0].payload.as_deref())
        .unwrap();
    host.find_command(gp.secondary_actions[1].command_id.as_str())
        .execute(gp.secondary_actions[1].payload.as_deref())
        .unwrap();

    let calls = launcher.open_calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls[0].0.starts_with("ms-settings:bluetooth") && !calls[0].2);
    assert_eq!(calls[1], ("gpedit.msc".to_owned(), None, false));
    assert_eq!(calls[2], ("gpedit.msc".to_owned(), None, true));
    drop(calls);

    // Command with non-trivial args (env.system rundll32 args) routes target + args + run_as_admin.
    let env_items = host.query("编辑系统环境变量");
    let env_item = env_items
        .iter()
        .find(|it| decode_target(&it.payload).target == "rundll32.exe")
        .expect("env.system item");
    let admin_act = env_item
        .secondary_actions
        .iter()
        .find(|a| a.label == "以管理员身份运行")
        .expect("env.system can elevate");
    host.find_command(&admin_act.command_id)
        .execute(admin_act.payload.as_deref())
        .unwrap();
    assert_eq!(
        launcher.open_calls.lock().unwrap().last().unwrap(),
        &(
            "rundll32.exe".to_owned(),
            Some("sysdm.cpl,EditEnvironmentVariables".to_owned()),
            true
        )
    );

    // Copy action writes exact command text to clipboard and does not touch launcher.
    let before = launcher.open_calls.lock().unwrap().len();
    let copy_act = gp
        .secondary_actions
        .iter()
        .find(|a| a.command_id == CMD_WIN_SETTINGS_COPY)
        .unwrap();
    host.find_command(&copy_act.command_id)
        .execute(copy_act.payload.as_deref())
        .unwrap();
    assert_eq!(launcher.open_calls.lock().unwrap().len(), before);
}

#[test]
fn win_settings_copy_action_updates_clipboard_via_core_like_host() {
    // Use ExtensionManager from nianova-core? Not a dev-dependency; verify copy handler via clipboard mock directly.
    let ext = WinSettingsExtension::new();
    let launcher = Arc::new(RecordingShellLauncher::new(Vec::new()));
    let clip = Arc::new(RecordingClipboard {
        written: Mutex::new(Vec::new()),
    });
    let mut host = MockHost::new(Some(launcher));
    host.clipboard = clip.clone();
    ext.activate(&mut host).unwrap();

    let gp = host
        .query("gpedit")
        .into_iter()
        .find(|it| decode_target(&it.payload).target == "gpedit.msc")
        .unwrap();
    let copy_act = gp
        .secondary_actions
        .iter()
        .find(|a| a.command_id == CMD_WIN_SETTINGS_COPY)
        .unwrap();
    host.find_command(&copy_act.command_id)
        .execute(copy_act.payload.as_deref())
        .unwrap();
    assert_eq!(
        clip.written.lock().unwrap().as_slice(),
        &["gpedit.msc".to_owned()]
    );
}

#[test]
fn win_settings_missing_home_edition_tool_is_filtered_out_while_uris_remain() {
    let ext = WinSettingsExtension::new();
    let launcher = Arc::new(RecordingShellLauncher::new(vec!["gpedit.msc"]));
    let mut host = MockHost::new(Some(launcher.clone()));
    ext.activate(&mut host).unwrap();

    assert!(
        launcher
            .probed
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "gpedit.msc"),
        "extension must probe gpedit.msc via launcher.system_tool_exists"
    );

    for q in ["gpedit", "组策略", "本地组策略编辑器"] {
        let items = host.query(q);
        assert!(
            items
                .iter()
                .all(|it| decode_target(&it.payload).target != "gpedit.msc"),
            "missing gpedit.msc must not appear for query {q}: {items:?}"
        );
    }

    // Other probed tools and ms-settings: URIs still appear.
    assert!(
        host.query("设备管理器")
            .iter()
            .any(|it| decode_target(&it.payload).target == "devmgmt.msc")
    );
    let bt = host.query("蓝牙");
    assert!(
        !bt.is_empty()
            && bt.iter().all(|it| decode_target(&it.payload)
                .target
                .starts_with("ms-settings:"))
    );
}

#[test]
fn win_settings_enable_disable_reenable_idempotent() {
    let ext = WinSettingsExtension::new();
    let launcher = Arc::new(RecordingShellLauncher::new(Vec::new()));
    let mut host = MockHost::new(Some(launcher));

    ext.activate(&mut host).unwrap();
    assert_eq!(host.commands.len(), 2);
    assert_eq!(host.providers.len(), 1);

    // Hold an old open handler before disabling: after deactivate its launcher slot is cleared.
    let stale_open_handler = host.find_command(CMD_WIN_SETTINGS_OPEN);
    let env_item = host.query("环境变量").pop().unwrap();

    ext.deactivate(&mut host);
    assert!(
        stale_open_handler
            .execute(env_item.payload.as_deref())
            .is_err(),
        "old command handler must fail once extension is deactivated"
    );
    host.clear_registries();

    // Re-enable cleanly without leftovers or duplicate registrations.
    ext.activate(&mut host).unwrap();
    assert_eq!(
        host.commands.len(),
        2,
        "no duplicate commands after re-enable"
    );
    assert_eq!(
        host.providers.len(),
        1,
        "no duplicate providers after re-enable"
    );
    host.find_command(CMD_WIN_SETTINGS_OPEN)
        .execute(env_item.payload.as_deref())
        .expect("re-enabled open handler works");
}

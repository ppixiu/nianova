use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use nianova_ext_sdk::{
    ActionGroup, CommandContribution, CommandHandler, ContextActionContribution, ContextActionSort,
    ContextMenuPolicy, EXT_API_VERSION, ExtensionHost, ExtensionKind, ExtensionManifest,
    FileCategory, FileEntry, FilePredicate, HostCapability, HostThumbnailProvider,
    HotkeyContribution, HotkeySpec, NianovaError, NianovaExtension, Permission, PreviewContent,
    PreviewProvider, PreviewProviderInfo, Result, SearchProvider, SearchQuery, SearchResultItem,
    SettingField, SettingFieldKind, TrayEntryContribution,
};
use nianova_store::{AppDataPaths, AppStorage, RunMode, SqliteAppStorage, StorageScope};
use parking_lot::Mutex;
use tempfile::TempDir;

use super::*;

fn open_test_storage() -> (TempDir, Arc<SqliteAppStorage>) {
    let dir = TempDir::new().unwrap();
    let paths = AppDataPaths {
        mode: RunMode::Custom,
        scope: StorageScope::User,
        root: dir.path().to_path_buf(),
    };
    let storage = Arc::new(SqliteAppStorage::open(paths).unwrap());
    (dir, storage)
}

fn make_manifest(id: &str, kind: ExtensionKind) -> ExtensionManifest {
    ExtensionManifest {
        id: id.into(),
        display_name: id.into(),
        version: "1.0.0".into(),
        api_version: EXT_API_VERSION,
        kind,
        description: format!("test extension {id}"),
        icon_key: None,
        permissions: vec![Permission::Storage, Permission::GlobalHotkey],
        can_disable: kind != ExtensionKind::Core,
        default_enabled: true,
    }
}

fn sample_image_entry() -> FileEntry {
    FileEntry {
        id: 1,
        name: "cat.png".into(),
        path: "C:\\pics\\cat.png".into(),
        parent_dir: "C:\\pics".into(),
        extension: "png".into(),
        category: FileCategory::Image,
        size_bytes: 2048,
        modified_ts: 1_700_000_000,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    }
}

fn sample_text_entry() -> FileEntry {
    FileEntry {
        id: 2,
        name: "notes.txt".into(),
        path: "C:\\docs\\notes.txt".into(),
        parent_dir: "C:\\docs".into(),
        extension: "txt".into(),
        category: FileCategory::Document,
        size_bytes: 128,
        modified_ts: 1_700_000_000,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    }
}

struct FnCommand(Arc<Mutex<Vec<Option<String>>>>);
impl CommandHandler for FnCommand {
    fn execute(&self, payload: Option<&str>) -> Result<()> {
        self.0.lock().push(payload.map(str::to_string));
        Ok(())
    }
}

struct DummySearchProvider {
    id: String,
    priority: i32,
}
impl SearchProvider for DummySearchProvider {
    fn id(&self) -> &str {
        &self.id
    }
    fn priority(&self) -> i32 {
        self.priority
    }
    fn query(&self, _query: &SearchQuery) -> Vec<SearchResultItem> {
        vec![]
    }
}

struct DummyPreviewProvider {
    id: String,
    ext: String,
    content: PreviewContent,
}
impl PreviewProvider for DummyPreviewProvider {
    fn id(&self) -> &str {
        &self.id
    }
    fn supports(&self, entry: &FileEntry) -> bool {
        entry.extension.eq_ignore_ascii_case(&self.ext)
    }
    fn preview(&self, _entry: &FileEntry) -> Result<PreviewContent> {
        Ok(self.content.clone())
    }
}

struct FullContractExtension {
    manifest: ExtensionManifest,
    hotkey: HotkeySpec,
    calls: Arc<Mutex<Vec<Option<String>>>>,
    deactivate_count: Arc<AtomicUsize>,
}

impl NianovaExtension for FullContractExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        let id = &self.manifest.id;
        host.register_command(CommandContribution {
            id: format!("{id}.run"),
            title: "Run".into(),
            description: "Run test command".into(),
            handler: Arc::new(FnCommand(self.calls.clone())),
        })?;
        host.register_hotkey(HotkeyContribution {
            id: format!("{id}.hotkey"),
            command_id: format!("{id}.run"),
            default_hotkey: self.hotkey.clone(),
            description: format!("Hotkey for {id}"),
        })?;
        host.register_search_provider(Arc::new(DummySearchProvider {
            id: format!("{id}.search"),
            priority: 50,
        }))?;
        host.register_context_action(ContextActionContribution {
            id: format!("{id}.action"),
            command_id: format!("{id}.run"),
            label: format!("Action {id}"),
            group: ActionGroup::Advanced,
            source_name: id.clone(),
            predicate: FilePredicate::Categories(vec![FileCategory::Image]),
            order: 10,
        })?;
        host.register_preview_provider(Arc::new(DummyPreviewProvider {
            id: format!("{id}.preview"),
            ext: "png".into(),
            content: PreviewContent::Markdown(format!("preview from {id}")),
        }))?;
        host.register_tray_entry(TrayEntryContribution {
            id: format!("{id}.tray"),
            command_id: format!("{id}.run"),
            label: format!("Tray {id}"),
            hotkey_hint: Some(self.hotkey.display()),
            order: 10,
        })?;
        host.register_settings_schema(vec![SettingField {
            key: "enabled_flag".into(),
            label: "Flag".into(),
            description: "Test toggle".into(),
            kind: SettingFieldKind::Toggle { default: true },
        }])?;
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {
        self.deactivate_count.fetch_add(1, Ordering::SeqCst);
    }
}

const TEST_CONTEXT_GATE_ID: &str = "official.ctx-gate";
const TEST_PREVIEW_GATE_ID: &str = "official.prev-gate";

struct GateExtension {
    manifest: ExtensionManifest,
    capability: Option<HostCapability>,
}
impl NianovaExtension for GateExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }
    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        if let Some(cap) = self.capability {
            host.claim_capability(cap)?;
        }
        Ok(())
    }
    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

struct FailingActivationExtension {
    manifest: ExtensionManifest,
    should_fail: Arc<AtomicBool>,
}

impl NianovaExtension for FailingActivationExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        let id = &self.manifest.id;
        host.register_command(CommandContribution {
            id: format!("{id}.cmd"),
            title: "Partial".into(),
            description: "".into(),
            handler: Arc::new(FnCommand(Arc::new(Mutex::new(Vec::new())))),
        })?;
        host.register_hotkey(HotkeyContribution {
            id: format!("{id}.hk"),
            command_id: format!("{id}.cmd"),
            default_hotkey: HotkeySpec::parse("Ctrl+Shift+K").unwrap(),
            description: "Partial hotkey".into(),
        })?;
        host.register_search_provider(Arc::new(DummySearchProvider {
            id: format!("{id}.sp"),
            priority: 1,
        }))?;
        host.register_context_action(ContextActionContribution {
            id: format!("{id}.ca"),
            command_id: format!("{id}.cmd"),
            label: "Partial action".into(),
            group: ActionGroup::Advanced,
            source_name: id.clone(),
            predicate: FilePredicate::Any,
            order: 1,
        })?;
        host.register_preview_provider(Arc::new(DummyPreviewProvider {
            id: format!("{id}.pp"),
            ext: "txt".into(),
            content: PreviewContent::MetadataOnly,
        }))?;
        host.register_tray_entry(TrayEntryContribution {
            id: format!("{id}.te"),
            command_id: format!("{id}.cmd"),
            label: "Partial tray".into(),
            hotkey_hint: None,
            order: 1,
        })?;
        host.register_settings_schema(vec![SettingField {
            key: "k".into(),
            label: "K".into(),
            description: "".into(),
            kind: SettingFieldKind::Toggle { default: false },
        }])?;

        if self.should_fail.load(Ordering::SeqCst) {
            return Err(NianovaError::Other("boom during activate".into()));
        }
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

#[derive(Default)]
struct RecordingClipboard(Arc<Mutex<Vec<String>>>);

impl nianova_ext_sdk::HostClipboard for RecordingClipboard {
    fn write_text(&self, text: &str) -> Result<()> {
        self.0.lock().push(text.to_owned());
        Ok(())
    }
}

struct ClipboardProbeExtension {
    manifest: ExtensionManifest,
    captured: Arc<Mutex<Option<Arc<dyn nianova_ext_sdk::HostClipboard>>>>,
    settings_reloads: Arc<AtomicUsize>,
}

impl NianovaExtension for ClipboardProbeExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        let clip = host.clipboard()?;
        *self.captured.lock() = Some(clip);
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}

    fn on_settings_changed(&self, host: &dyn ExtensionHost) {
        if host
            .storage()
            .get_setting_json("k")
            .ok()
            .flatten()
            .is_some()
        {
            self.settings_reloads.fetch_add(1, Ordering::SeqCst);
        }
    }
}

struct PrioritizedPreviewProvider {
    id: &'static str,
    priority: i32,
    text: &'static str,
}

impl PreviewProvider for PrioritizedPreviewProvider {
    fn id(&self) -> &str {
        self.id
    }

    fn priority(&self) -> i32 {
        self.priority
    }

    fn supports(&self, entry: &FileEntry) -> bool {
        entry.extension.eq_ignore_ascii_case("txt")
    }

    fn preview(&self, _entry: &FileEntry) -> Result<PreviewContent> {
        Ok(PreviewContent::Text {
            text: self.text.to_owned(),
            language: None,
        })
    }
}

struct MultiPreviewExtension {
    manifest: ExtensionManifest,
    providers: Vec<Arc<dyn PreviewProvider>>,
}

impl NianovaExtension for MultiPreviewExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        for p in &self.providers {
            host.register_preview_provider(Arc::clone(p))?;
        }
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

struct ActionListExtension {
    manifest: ExtensionManifest,
    actions: Vec<ContextActionContribution>,
}

impl NianovaExtension for ActionListExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        for a in &self.actions {
            host.register_context_action(a.clone())?;
        }
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

struct RecordingNotifier(EventBus);
impl nianova_ext_sdk::HostNotifier for RecordingNotifier {
    fn notify(&self, message: &str) {
        self.0
            .publish(&CoreEvent::StatusMessage(message.to_owned()));
    }
}

mod contributions;
mod events_settings;
mod hotkeys;
mod lifecycle;
mod ocr;
mod permissions;

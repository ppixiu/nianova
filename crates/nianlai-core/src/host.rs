//! Extension host, declarative contribution registries, and transactional lifecycle manager.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nianlai_ext_sdk::{
    ActionGroup, CommandContribution, ContextActionContribution, ExtensionHost, ExtensionKind,
    ExtensionManifest, ExtensionStorage, FileEntry, HotkeyContribution, HotkeySpec, NianlaiError,
    NianlaiExtension, PreviewContent, PreviewProvider, Result, SearchProvider, SettingField,
    TrayEntryContribution, validate_namespaced_id,
};
use nianlai_store::AppStorage;

use crate::core_module::{EXT_CONTEXT_MENU_ID, EXT_PREVIEW_ID};
use crate::events::{CoreEvent, EventBus};
use crate::hotkeys::{HotkeyBinding, HotkeyManager};

/// Public runtime status snapshot for an extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionStatus {
    pub manifest: ExtensionManifest,
    pub enabled: bool,
    pub active: bool,
    pub last_error: Option<String>,
}

#[derive(Default)]
struct OwnedContributions {
    command_ids: Vec<String>,
    search_provider_ids: Vec<String>,
    context_action_ids: Vec<String>,
    preview_provider_ids: Vec<String>,
    tray_entry_ids: Vec<String>,
    settings_schema_ext_id: Option<String>,
}

#[derive(Default)]
struct ContributionRegistries {
    commands: BTreeMap<String, CommandContribution>,
    search_providers: BTreeMap<String, Arc<dyn SearchProvider>>,
    context_actions: BTreeMap<String, ContextActionContribution>,
    preview_providers: BTreeMap<String, Arc<dyn PreviewProvider>>,
    tray_entries: BTreeMap<String, TrayEntryContribution>,
    settings_schemas: BTreeMap<String, Vec<SettingField>>,
}

impl ContributionRegistries {
    fn remove_owned(&mut self, owned: &OwnedContributions) {
        for id in &owned.command_ids {
            self.commands.remove(id);
        }
        for id in &owned.search_provider_ids {
            self.search_providers.remove(id);
        }
        for id in &owned.context_action_ids {
            self.context_actions.remove(id);
        }
        for id in &owned.preview_provider_ids {
            self.preview_providers.remove(id);
        }
        for id in &owned.tray_entry_ids {
            self.tray_entries.remove(id);
        }
        if let Some(ext_id) = &owned.settings_schema_ext_id {
            self.settings_schemas.remove(ext_id);
        }
    }
}

struct ExtensionRecord {
    ext: Arc<dyn NianlaiExtension>,
    storage: Box<dyn ExtensionStorage>,
    enabled: bool,
    active: bool,
    last_error: Option<String>,
    owned: OwnedContributions,
}

struct ScopedExtensionHost<'a> {
    ext_id: &'a str,
    registries: &'a mut ContributionRegistries,
    hotkeys: &'a mut HotkeyManager,
    hotkey_overrides: &'a BTreeMap<String, HotkeySpec>,
    storage: &'a dyn ExtensionStorage,
    events: &'a EventBus,
    staged: &'a mut OwnedContributions,
}

impl ScopedExtensionHost<'_> {
    fn insert_unique<T>(
        map: &mut BTreeMap<String, T>,
        id: &str,
        value: T,
        kind: &str,
        tracked: &mut Vec<String>,
    ) -> Result<()> {
        validate_namespaced_id(id)?;
        if map.contains_key(id) {
            return Err(NianlaiError::AlreadyRegistered(format!("{kind} {id}")));
        }
        map.insert(id.to_string(), value);
        tracked.push(id.to_string());
        Ok(())
    }
}

impl ExtensionHost for ScopedExtensionHost<'_> {
    fn extension_id(&self) -> &str {
        self.ext_id
    }

    fn register_command(&mut self, contribution: CommandContribution) -> Result<()> {
        let id = contribution.id.clone();
        Self::insert_unique(
            &mut self.registries.commands,
            &id,
            contribution,
            "command",
            &mut self.staged.command_ids,
        )
    }

    fn register_hotkey(&mut self, contribution: HotkeyContribution) -> Result<()> {
        validate_namespaced_id(&contribution.id)?;
        let label = if contribution.description.trim().is_empty() {
            contribution.command_id.clone()
        } else {
            contribution.description.clone()
        };

        if let Some(override_spec) = self.hotkey_overrides.get(&contribution.id) {
            let override_binding = HotkeyBinding {
                id: contribution.id.clone(),
                extension_id: self.ext_id.to_string(),
                command_id: contribution.command_id.clone(),
                label: label.clone(),
                current: override_spec.clone(),
                default: contribution.default_hotkey.clone(),
                os_id: None,
            };
            match self.hotkeys.register_binding(override_binding) {
                Ok(()) => return Ok(()),
                Err(NianlaiError::Conflict(msg)) => {
                    tracing::warn!(
                        hotkey_id = %contribution.id,
                        override_key = %override_spec.display(),
                        reason = %msg,
                        "hotkey override conflicts; falling back to default"
                    );
                }
                Err(err) => return Err(err),
            }
        }

        self.hotkeys.register_binding(HotkeyBinding {
            id: contribution.id,
            extension_id: self.ext_id.to_string(),
            command_id: contribution.command_id,
            label,
            current: contribution.default_hotkey.clone(),
            default: contribution.default_hotkey,
            os_id: None,
        })
    }

    fn register_search_provider(&mut self, provider: Arc<dyn SearchProvider>) -> Result<()> {
        let id = provider.id().to_string();
        Self::insert_unique(
            &mut self.registries.search_providers,
            &id,
            provider,
            "search provider",
            &mut self.staged.search_provider_ids,
        )
    }

    fn register_context_action(&mut self, contribution: ContextActionContribution) -> Result<()> {
        let id = contribution.id.clone();
        Self::insert_unique(
            &mut self.registries.context_actions,
            &id,
            contribution,
            "context action",
            &mut self.staged.context_action_ids,
        )
    }

    fn register_preview_provider(&mut self, provider: Arc<dyn PreviewProvider>) -> Result<()> {
        let id = provider.id().to_string();
        Self::insert_unique(
            &mut self.registries.preview_providers,
            &id,
            provider,
            "preview provider",
            &mut self.staged.preview_provider_ids,
        )
    }

    fn register_tray_entry(&mut self, contribution: TrayEntryContribution) -> Result<()> {
        let id = contribution.id.clone();
        Self::insert_unique(
            &mut self.registries.tray_entries,
            &id,
            contribution,
            "tray entry",
            &mut self.staged.tray_entry_ids,
        )
    }

    fn register_settings_schema(&mut self, fields: Vec<SettingField>) -> Result<()> {
        if self.registries.settings_schemas.contains_key(self.ext_id) {
            return Err(NianlaiError::AlreadyRegistered(format!(
                "settings schema {}",
                self.ext_id
            )));
        }
        self.registries
            .settings_schemas
            .insert(self.ext_id.to_string(), fields);
        self.staged.settings_schema_ext_id = Some(self.ext_id.to_string());
        Ok(())
    }

    fn storage(&self) -> &dyn ExtensionStorage {
        self.storage
    }

    fn emit_command(&self, command_id: &str, payload: Option<&str>) -> Result<()> {
        dispatch_command(&self.registries.commands, self.events, command_id, payload)
    }
}

struct DeactivateExtensionHost<'a> {
    ext_id: &'a str,
    commands: &'a BTreeMap<String, CommandContribution>,
    storage: &'a dyn ExtensionStorage,
    events: &'a EventBus,
}

impl ExtensionHost for DeactivateExtensionHost<'_> {
    fn extension_id(&self) -> &str {
        self.ext_id
    }

    fn register_command(&mut self, _contribution: CommandContribution) -> Result<()> {
        Err(NianlaiError::InvalidInput(
            "cannot register contributions during deactivation".into(),
        ))
    }

    fn register_hotkey(&mut self, _contribution: HotkeyContribution) -> Result<()> {
        Err(NianlaiError::InvalidInput(
            "cannot register contributions during deactivation".into(),
        ))
    }

    fn register_search_provider(&mut self, _provider: Arc<dyn SearchProvider>) -> Result<()> {
        Err(NianlaiError::InvalidInput(
            "cannot register contributions during deactivation".into(),
        ))
    }

    fn register_context_action(&mut self, _contribution: ContextActionContribution) -> Result<()> {
        Err(NianlaiError::InvalidInput(
            "cannot register contributions during deactivation".into(),
        ))
    }

    fn register_preview_provider(&mut self, _provider: Arc<dyn PreviewProvider>) -> Result<()> {
        Err(NianlaiError::InvalidInput(
            "cannot register contributions during deactivation".into(),
        ))
    }

    fn register_tray_entry(&mut self, _contribution: TrayEntryContribution) -> Result<()> {
        Err(NianlaiError::InvalidInput(
            "cannot register contributions during deactivation".into(),
        ))
    }

    fn register_settings_schema(&mut self, _fields: Vec<SettingField>) -> Result<()> {
        Err(NianlaiError::InvalidInput(
            "cannot register contributions during deactivation".into(),
        ))
    }

    fn storage(&self) -> &dyn ExtensionStorage {
        self.storage
    }

    fn emit_command(&self, command_id: &str, payload: Option<&str>) -> Result<()> {
        dispatch_command(self.commands, self.events, command_id, payload)
    }
}

fn dispatch_command(
    commands: &BTreeMap<String, CommandContribution>,
    events: &EventBus,
    command_id: &str,
    payload: Option<&str>,
) -> Result<()> {
    let command = commands
        .get(command_id)
        .ok_or_else(|| NianlaiError::NotFound(format!("command not found: {command_id}")))?;
    command.handler.execute(payload)?;
    events.publish(&CoreEvent::CommandExecuted {
        command_id: command_id.to_string(),
    });
    Ok(())
}

/// Single owner of extensions, sandboxed storage, hotkeys, events, and all 7 contribution registries.
pub struct ExtensionManager {
    storage: Arc<dyn AppStorage>,
    events: EventBus,
    hotkeys: HotkeyManager,
    hotkey_overrides: BTreeMap<String, HotkeySpec>,
    registries: ContributionRegistries,
    extensions: BTreeMap<String, ExtensionRecord>,
    order: Vec<String>,
}

impl ExtensionManager {
    /// Creates a new manager backed by `storage` and publishing lifecycle events to `events`.
    pub fn new(storage: Arc<dyn AppStorage>, events: EventBus) -> Self {
        Self {
            storage,
            events,
            hotkeys: HotkeyManager::new(),
            hotkey_overrides: BTreeMap::new(),
            registries: ContributionRegistries::default(),
            extensions: BTreeMap::new(),
            order: Vec::new(),
        }
    }

    /// Validates and registers an extension without activating it yet.
    pub fn register(&mut self, ext: Box<dyn NianlaiExtension>) -> Result<()> {
        let manifest = ext.manifest();
        manifest.validate()?;
        let id = manifest.id.clone();
        if self.extensions.contains_key(&id) {
            return Err(NianlaiError::AlreadyRegistered(format!("extension {id}")));
        }
        let storage = self.storage.for_extension(&id)?;
        self.extensions.insert(
            id.clone(),
            ExtensionRecord {
                ext: Arc::from(ext),
                storage,
                enabled: false,
                active: false,
                last_error: None,
                owned: OwnedContributions::default(),
            },
        );
        self.order.push(id);
        Ok(())
    }

    /// Reconciles active extensions against `disabled` and `overrides`.
    ///
    /// Core extensions are always activated first regardless of `disabled`.
    pub fn activate_all(
        &mut self,
        disabled: &BTreeSet<String>,
        overrides: &BTreeMap<String, HotkeySpec>,
    ) {
        self.hotkey_overrides = overrides.clone();

        let mut core_ids = Vec::new();
        let mut other_ids = Vec::new();
        for id in &self.order {
            let is_core = self
                .extensions
                .get(id)
                .is_some_and(|rec| rec.ext.manifest().kind == ExtensionKind::Core);
            if is_core {
                core_ids.push(id.clone());
            } else {
                other_ids.push(id.clone());
            }
        }

        for id in core_ids.into_iter().chain(other_ids) {
            let (is_core, default_enabled, was_active) = {
                let rec = self.extensions.get(&id).expect("extension registered");
                let m = rec.ext.manifest();
                (m.kind == ExtensionKind::Core, m.default_enabled, rec.active)
            };
            let should_enable = is_core || (default_enabled && !disabled.contains(&id));

            if should_enable {
                if !was_active {
                    let _ = self.activate_record(&id);
                }
            } else {
                if was_active {
                    self.deactivate_record(&id);
                } else if let Some(rec) = self.extensions.get_mut(&id) {
                    rec.enabled = false;
                }
            }
        }

        self.events.publish(&CoreEvent::ExtensionsChanged);
    }

    /// Enables or disables a registered extension transactionally.
    pub fn set_enabled(&mut self, ext_id: &str, enabled: bool) -> Result<()> {
        let (can_disable, is_core, was_enabled, was_active) = {
            let rec = self
                .extensions
                .get(ext_id)
                .ok_or_else(|| NianlaiError::NotFound(format!("extension not found: {ext_id}")))?;
            let m = rec.ext.manifest();
            (
                m.can_disable,
                m.kind == ExtensionKind::Core,
                rec.enabled,
                rec.active,
            )
        };

        if !enabled {
            if is_core || !can_disable {
                return Err(NianlaiError::PermissionDenied(format!(
                    "extension {ext_id} cannot be disabled"
                )));
            }
            if !was_enabled && !was_active {
                return Ok(());
            }
            self.deactivate_record(ext_id);
            self.events.publish(&CoreEvent::ExtensionsChanged);
            return Ok(());
        }

        if was_enabled && was_active {
            return Ok(());
        }

        let result = self.activate_record(ext_id);
        self.events.publish(&CoreEvent::ExtensionsChanged);
        result
    }

    fn activate_record(&mut self, ext_id: &str) -> Result<()> {
        let mut staged = OwnedContributions::default();
        let result = {
            let rec = self.extensions.get(ext_id).expect("extension registered");
            let mut host = ScopedExtensionHost {
                ext_id,
                registries: &mut self.registries,
                hotkeys: &mut self.hotkeys,
                hotkey_overrides: &self.hotkey_overrides,
                storage: rec.storage.as_ref(),
                events: &self.events,
                staged: &mut staged,
            };
            rec.ext.activate(&mut host)
        };

        match result {
            Ok(()) => {
                let rec = self
                    .extensions
                    .get_mut(ext_id)
                    .expect("extension registered");
                rec.enabled = true;
                rec.active = true;
                rec.last_error = None;
                rec.owned = staged;
                Ok(())
            }
            Err(err) => {
                self.registries.remove_owned(&staged);
                self.hotkeys.remove_by_extension_deferred(ext_id);
                tracing::warn!(ext_id, error = %err, "extension activation failed; rolled back");
                let rec = self
                    .extensions
                    .get_mut(ext_id)
                    .expect("extension registered");
                rec.enabled = true;
                rec.active = false;
                rec.last_error = Some(err.to_string());
                rec.owned = OwnedContributions::default();
                Err(err)
            }
        }
    }

    fn deactivate_record(&mut self, ext_id: &str) {
        let owned = {
            let rec = self
                .extensions
                .get_mut(ext_id)
                .expect("extension registered");
            let mut host = DeactivateExtensionHost {
                ext_id,
                commands: &self.registries.commands,
                storage: rec.storage.as_ref(),
                events: &self.events,
            };
            rec.ext.deactivate(&mut host);
            rec.enabled = false;
            rec.active = false;
            std::mem::take(&mut rec.owned)
        };

        self.registries.remove_owned(&owned);
        self.hotkeys.remove_by_extension_deferred(ext_id);
    }

    fn is_active(&self, ext_id: &str) -> bool {
        self.extensions.get(ext_id).is_some_and(|rec| rec.active)
    }

    /// Returns whether `ext_id` is currently enabled.
    pub fn is_enabled(&self, ext_id: &str) -> bool {
        self.extensions.get(ext_id).is_some_and(|rec| rec.enabled)
    }

    /// Returns runtime statuses in deterministic registration order.
    pub fn list_statuses(&self) -> Vec<ExtensionStatus> {
        self.order
            .iter()
            .filter_map(|id| self.extensions.get(id))
            .map(|rec| ExtensionStatus {
                manifest: rec.ext.manifest().clone(),
                enabled: rec.enabled,
                active: rec.active,
                last_error: rec.last_error.clone(),
            })
            .collect()
    }

    /// Executes a registered command and publishes [`CoreEvent::CommandExecuted`].
    pub fn execute_command(&self, command_id: &str, payload: Option<&str>) -> Result<()> {
        dispatch_command(&self.registries.commands, &self.events, command_id, payload)
    }

    /// Returns registered search providers sorted by priority descending.
    pub fn search_providers(&self) -> Vec<Arc<dyn SearchProvider>> {
        let mut providers: Vec<Arc<dyn SearchProvider>> =
            self.registries.search_providers.values().cloned().collect();
        providers.sort_by(|a, b| b.priority().cmp(&a.priority()).then_with(|| a.id().cmp(b.id())));
        providers
    }

    /// Returns `(core_actions, advanced_actions)` matching `entry`, sorted by `order`.
    ///
    /// `advanced_actions` is empty unless [`EXT_CONTEXT_MENU_ID`] is active.
    pub fn context_actions_for(
        &self,
        entry: &FileEntry,
    ) -> (Vec<ContextActionContribution>, Vec<ContextActionContribution>) {
        let advanced_enabled = self.is_active(EXT_CONTEXT_MENU_ID);
        let mut core_actions = Vec::new();
        let mut advanced_actions = Vec::new();

        for action in self.registries.context_actions.values() {
            if !action.predicate.matches(entry) {
                continue;
            }
            match action.group {
                ActionGroup::Core => core_actions.push(action.clone()),
                ActionGroup::Advanced if advanced_enabled => advanced_actions.push(action.clone()),
                ActionGroup::Advanced => {}
            }
        }

        core_actions.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
        advanced_actions.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
        (core_actions, advanced_actions)
    }

    /// Resolves preview content for `entry`, or `Ok(None)` if preview is disabled or unsupported.
    pub fn preview_for(&self, entry: &FileEntry) -> Result<Option<PreviewContent>> {
        if !self.is_active(EXT_PREVIEW_ID) {
            return Ok(None);
        }
        let Some(provider) = self
            .registries
            .preview_providers
            .values()
            .find(|p| p.supports(entry))
        else {
            return Ok(None);
        };
        provider.preview(entry).map(Some)
    }

    /// Returns registered tray entries sorted by `order`.
    pub fn tray_entries(&self) -> Vec<TrayEntryContribution> {
        let mut entries: Vec<TrayEntryContribution> =
            self.registries.tray_entries.values().cloned().collect();
        entries.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
        entries
    }

    /// Returns registered declarative settings schemas paired with their extension ID.
    pub fn settings_schemas(&self) -> Vec<(String, Vec<SettingField>)> {
        self.registries
            .settings_schemas
            .iter()
            .map(|(ext_id, fields)| (ext_id.clone(), fields.clone()))
            .collect()
    }

    /// Returns a read-only reference to the hotkey manager.
    pub fn hotkeys(&self) -> &HotkeyManager {
        &self.hotkeys
    }

    /// Returns a mutable reference to the hotkey manager.
    pub fn hotkeys_mut(&mut self) -> &mut HotkeyManager {
        &mut self.hotkeys
    }

    /// Records a hotkey override so rebound shortcuts persist across extension disable/re-enable.
    pub fn set_hotkey_override(&mut self, binding_id: &str, spec: HotkeySpec) {
        self.hotkey_overrides.insert(binding_id.to_string(), spec);
    }
}

//! Hotkey registry with conflict detection, transactional rebinding, and OS sync.

use std::collections::{BTreeMap, HashMap};

use nianlai_ext_sdk::{HotkeySpec, NianlaiError, Result};

/// Runtime hotkey binding owned by core or an extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotkeyBinding {
    pub id: String,
    pub extension_id: String,
    pub command_id: String,
    pub label: String,
    pub current: HotkeySpec,
    pub default: HotkeySpec,
    pub os_id: Option<u32>,
}

/// Manages logical hotkey bindings and tracks their OS registration IDs.
#[derive(Default)]
pub struct HotkeyManager {
    bindings: BTreeMap<String, HotkeyBinding>,
    os_index: HashMap<u32, String>,
    stale_os_ids: Vec<u32>,
}

impl HotkeyManager {
    /// Creates an empty hotkey manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a binding after checking for duplicate IDs, OS IDs, and key conflicts.
    pub fn register_binding(&mut self, binding: HotkeyBinding) -> Result<()> {
        if self.bindings.contains_key(&binding.id) {
            return Err(NianlaiError::AlreadyRegistered(format!(
                "hotkey binding {}",
                binding.id
            )));
        }
        if let Some(owner) = self.check_conflict(&binding.id, &binding.current) {
            return Err(NianlaiError::Conflict(format!(
                "hotkey {} conflicts with {owner}",
                binding.current.display()
            )));
        }
        if let Some(os_id) = binding.os_id {
            if self.os_index.contains_key(&os_id) {
                return Err(NianlaiError::Conflict(format!(
                    "hotkey OS id {os_id} is already mapped"
                )));
            }
            self.os_index.insert(os_id, binding.id.clone());
        }
        self.bindings.insert(binding.id.clone(), binding);
        Ok(())
    }

    /// Removes all bindings owned by `ext_id`, invoking `unregister_os` for registered OS IDs.
    pub fn unregister_by_extension<F>(&mut self, ext_id: &str, mut unregister_os: F)
    where
        F: FnMut(u32),
    {
        let ids: Vec<String> = self
            .bindings
            .iter()
            .filter(|(_, binding)| binding.extension_id == ext_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(removed) = self.bindings.remove(&id)
                && let Some(os_id) = removed.os_id
            {
                self.os_index.remove(&os_id);
                unregister_os(os_id);
            }
        }
    }

    /// Removes all bindings owned by `ext_id`, deferring OS unregistration until the next sync.
    pub(crate) fn remove_by_extension_deferred(&mut self, ext_id: &str) {
        let mut removed_os_ids = Vec::new();
        self.unregister_by_extension(ext_id, |os_id| removed_os_ids.push(os_id));
        self.stale_os_ids.extend(removed_os_ids);
    }

    /// Returns the conflicting owner label if another binding already uses `candidate`.
    pub fn check_conflict(&self, binding_id: &str, candidate: &HotkeySpec) -> Option<String> {
        let target_key = candidate.canonical_key();
        self.bindings.values().find_map(|binding| {
            if binding.id != binding_id && binding.current.canonical_key() == target_key {
                let owner = if binding.label.trim().is_empty() {
                    binding.id.clone()
                } else {
                    binding.label.clone()
                };
                Some(owner)
            } else {
                None
            }
        })
    }

    /// Rebinds `binding_id` to `new_spec`, rolling back the old OS hotkey if registration fails.
    pub fn rebind<R, U>(
        &mut self,
        binding_id: &str,
        new_spec: HotkeySpec,
        mut register_os: R,
        mut unregister_os: U,
    ) -> Result<()>
    where
        R: FnMut(&HotkeySpec) -> Result<u32>,
        U: FnMut(u32),
    {
        if !self.bindings.contains_key(binding_id) {
            return Err(NianlaiError::NotFound(format!(
                "hotkey binding not found: {binding_id}"
            )));
        }
        if let Some(owner) = self.check_conflict(binding_id, &new_spec) {
            return Err(NianlaiError::Conflict(format!(
                "hotkey {} conflicts with {owner}",
                new_spec.display()
            )));
        }

        let (old_spec, old_os_id) = {
            let binding = self.bindings.get(binding_id).expect("checked above");
            (binding.current.clone(), binding.os_id)
        };

        if old_spec == new_spec && old_os_id.is_some() {
            return Ok(());
        }

        if let Some(os_id) = old_os_id {
            self.os_index.remove(&os_id);
            self.bindings.get_mut(binding_id).expect("checked above").os_id = None;
            unregister_os(os_id);
        }

        match register_os(&new_spec) {
            Ok(new_os_id) => {
                let binding = self.bindings.get_mut(binding_id).expect("checked above");
                binding.current = new_spec;
                binding.os_id = Some(new_os_id);
                self.os_index.insert(new_os_id, binding_id.to_string());
                Ok(())
            }
            Err(err) => {
                if old_os_id.is_some() {
                    match register_os(&old_spec) {
                        Ok(restored_os_id) => {
                            let binding =
                                self.bindings.get_mut(binding_id).expect("checked above");
                            binding.os_id = Some(restored_os_id);
                            self.os_index
                                .insert(restored_os_id, binding_id.to_string());
                        }
                        Err(rollback_err) => {
                            tracing::warn!(
                                binding_id,
                                hotkey = %old_spec.display(),
                                error = %rollback_err,
                                "failed to roll back previous OS hotkey"
                            );
                        }
                    }
                }
                Err(err)
            }
        }
    }

    /// Unregisters any stale OS IDs from deferred removals and registers all unregistered bindings.
    ///
    /// Failures are logged and returned without panicking.
    pub fn sync_os_hotkeys<R, U>(
        &mut self,
        mut register_os: R,
        mut unregister_os: U,
    ) -> Vec<(String, NianlaiError)>
    where
        R: FnMut(&HotkeySpec) -> Result<u32>,
        U: FnMut(u32),
    {
        for stale_id in self.stale_os_ids.drain(..) {
            unregister_os(stale_id);
        }

        let unregistered_ids: Vec<String> = self
            .bindings
            .iter()
            .filter(|(_, binding)| binding.os_id.is_none())
            .map(|(id, _)| id.clone())
            .collect();

        let mut failures = Vec::new();
        for id in unregistered_ids {
            let spec = self
                .bindings
                .get(&id)
                .expect("binding exists")
                .current
                .clone();
            match register_os(&spec) {
                Ok(os_id) => {
                    if let Some(prev_owner) = self.os_index.insert(os_id, id.clone())
                        && prev_owner != id
                    {
                        tracing::warn!(
                            os_id,
                            prev_owner,
                            new_owner = id,
                            "OS hotkey ID collision during sync"
                        );
                    }
                    if let Some(binding) = self.bindings.get_mut(&id) {
                        binding.os_id = Some(os_id);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        binding_id = %id,
                        hotkey = %spec.display(),
                        error = %err,
                        "failed to register global hotkey"
                    );
                    failures.push((id, err));
                }
            }
        }
        failures
    }

    /// Clears all tracked OS registration IDs while preserving logical bindings
    /// so a subsequent [`Self::sync_os_hotkeys`] call re-registers them.
    ///
    /// Returns all cleared OS IDs (including any pending stale IDs) so the caller
    /// can unregister them from the OS backend.
    pub fn suspend_os_hotkeys(&mut self) -> Vec<u32> {
        let mut os_ids = Vec::new();
        for binding in self.bindings.values_mut() {
            if let Some(os_id) = binding.os_id.take() {
                os_ids.push(os_id);
            }
        }
        self.os_index.clear();
        os_ids.append(&mut self.stale_os_ids);
        os_ids
    }

    /// Looks up `(binding_id, command_id)` for a triggered OS hotkey ID.
    pub fn lookup_command_by_os_id(&self, os_id: u32) -> Option<(String, String)> {
        let binding_id = self.os_index.get(&os_id)?;
        let binding = self.bindings.get(binding_id)?;
        Some((binding.id.clone(), binding.command_id.clone()))
    }

    /// Returns all currently registered bindings in deterministic ID order.
    pub fn list(&self) -> Vec<HotkeyBinding> {
        self.bindings.values().cloned().collect()
    }
}

//! Global hotkey registration wrapper around `global-hotkey`.

use std::str::FromStr;

use async_channel::Sender;
use global_hotkey::hotkey::{HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use nianlai_ext_sdk::{HotkeySpec, NianlaiError, Result};

use crate::types::HotkeyEvent;

/// Converts a serializable [`HotkeySpec`] into a `global_hotkey::hotkey::HotKey`.
pub fn hotkey_spec_to_native(spec: &HotkeySpec) -> Result<HotKey> {
    let raw_key = spec.key.trim();
    if raw_key.is_empty() {
        return Err(NianlaiError::InvalidInput(
            "hotkey key cannot be empty".into(),
        ));
    }
    if raw_key.contains('+') {
        return Err(NianlaiError::InvalidInput(format!(
            "hotkey key must not contain '+': {raw_key:?}"
        )));
    }

    let key_token = match raw_key.to_ascii_lowercase().as_str() {
        "return" => "Enter",
        "del" => "Delete",
        "ins" => "Insert",
        "pgup" => "PageUp",
        "pgdown" => "PageDown",
        "plus" | "=" => "Equal",
        "arrowup" => "ArrowUp",
        "arrowdown" => "ArrowDown",
        "arrowleft" => "ArrowLeft",
        "arrowright" => "ArrowRight",
        _ => raw_key,
    };

    let parsed = HotKey::from_str(key_token).map_err(|err| {
        NianlaiError::InvalidInput(format!("unsupported hotkey key {raw_key:?}: {err}"))
    })?;

    let mut mods = Modifiers::empty();
    if spec.ctrl {
        mods |= Modifiers::CONTROL;
    }
    if spec.alt {
        mods |= Modifiers::ALT;
    }
    if spec.shift {
        mods |= Modifiers::SHIFT;
    }
    if spec.meta {
        mods |= Modifiers::META;
    }

    let opt_mods = if mods.is_empty() { None } else { Some(mods) };
    Ok(HotKey::new(opt_mods, parsed.key))
}

/// Manages OS-level global hotkeys on the UI/event-loop thread.
///
/// `GlobalHotKeyManager` is intentionally not `Send`/`Sync` so registration stays
/// bound to the thread pumping the OS event loop.
pub struct GlobalHotkeyBackend {
    manager: GlobalHotKeyManager,
}

impl GlobalHotkeyBackend {
    /// Creates a new global hotkey manager bound to the current thread's event loop.
    pub fn new() -> Result<Self> {
        let manager = GlobalHotKeyManager::new().map_err(|err| {
            NianlaiError::Platform(format!("failed to create hotkey manager: {err}"))
        })?;
        Ok(Self { manager })
    }

    /// Registers `spec` with the OS and returns its numeric hotkey ID.
    pub fn register(&self, spec: &HotkeySpec) -> Result<u32> {
        let native = hotkey_spec_to_native(spec)?;
        let id = native.id();
        self.manager.register(native).map_err(|err| {
            NianlaiError::Platform(format!(
                "failed to register hotkey {}: {err}",
                spec.display()
            ))
        })?;
        Ok(id)
    }

    /// Unregisters `spec` from the OS.
    pub fn unregister(&self, spec: &HotkeySpec) -> Result<()> {
        let native = hotkey_spec_to_native(spec)?;
        self.manager.unregister(native).map_err(|err| {
            NianlaiError::Platform(format!(
                "failed to unregister hotkey {}: {err}",
                spec.display()
            ))
        })
    }

    /// Installs the process-wide hotkey event forwarder.
    ///
    /// `global-hotkey` stores this callback in a `OnceCell`, so only the first call takes effect.
    pub fn set_event_handler(tx: Sender<HotkeyEvent>) {
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            let _ = tx.try_send(HotkeyEvent {
                id: event.id(),
                pressed: matches!(event.state(), HotKeyState::Pressed),
            });
        }));
    }
}

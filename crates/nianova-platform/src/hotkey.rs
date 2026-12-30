//! Native Win32 global hotkey registration using a hidden top-level message window.

use std::cell::RefCell;
use std::collections::HashSet;
use std::marker::PhantomData;
use std::ptr;
use std::rc::Rc;
use std::sync::{Mutex, OnceLock, PoisonError};

use async_channel::Sender;
use nianova_ext_sdk::{HotkeySpec, NianovaError, Result};
use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey,
    VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_INSERT, VK_LEFT, VK_NEXT,
    VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7, VK_OEM_COMMA,
    VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB,
    VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassExW, WM_HOTKEY, WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

use crate::types::HotkeyEvent;

const HOTKEY_CLASS_NAME: &str = "NianovaGlobalHotkeyWindow";

static EVENT_SENDER: OnceLock<Mutex<Option<Sender<HotkeyEvent>>>> = OnceLock::new();

fn event_sender_slot() -> &'static Mutex<Option<Sender<HotkeyEvent>>> {
    EVENT_SENDER.get_or_init(|| Mutex::new(None))
}

/// Native Win32 hotkey parameters for `RegisterHotKey`.
///
/// `mods` contains pure modifier flags (`MOD_CONTROL`/`MOD_ALT`/`MOD_SHIFT`/`MOD_WIN`);
/// `MOD_NOREPEAT` is attached by [`GlobalHotkeyBackend::register`] and is not part of `mods`.
/// `id` is deterministically derived from `(mods, vk)` and lies in `0x0001..=0xBFFF`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeHotkey {
    pub mods: u32,
    pub vk: u32,
    pub id: u32,
}

/// Converts a serializable [`HotkeySpec`] into native Win32 hotkey parameters.
pub fn hotkey_spec_to_native(spec: &HotkeySpec) -> Result<NativeHotkey> {
    let raw_key = spec.key.trim();
    if raw_key.is_empty() {
        return Err(NianovaError::InvalidInput(
            "hotkey key cannot be empty".into(),
        ));
    }
    if raw_key.contains('+') {
        return Err(NianovaError::InvalidInput(format!(
            "hotkey key must not contain '+': {raw_key:?}"
        )));
    }

    let lower = raw_key.to_ascii_lowercase();
    let vk: u32 = match lower.as_str() {
        "space" => u32::from(VK_SPACE),
        "enter" | "return" => u32::from(VK_RETURN),
        "tab" => u32::from(VK_TAB),
        "escape" | "esc" => u32::from(VK_ESCAPE),
        "backspace" => u32::from(VK_BACK),
        "delete" | "del" => u32::from(VK_DELETE),
        "insert" | "ins" => u32::from(VK_INSERT),
        "home" => u32::from(VK_HOME),
        "end" => u32::from(VK_END),
        "pageup" | "pgup" => u32::from(VK_PRIOR),
        "pagedown" | "pgdown" | "pgdn" => u32::from(VK_NEXT),
        "up" | "arrowup" => u32::from(VK_UP),
        "down" | "arrowdown" => u32::from(VK_DOWN),
        "left" | "arrowleft" => u32::from(VK_LEFT),
        "right" | "arrowright" => u32::from(VK_RIGHT),
        "plus" | "=" => u32::from(VK_OEM_PLUS),
        "minus" | "-" => u32::from(VK_OEM_MINUS),
        "comma" | "," => u32::from(VK_OEM_COMMA),
        "period" | "." => u32::from(VK_OEM_PERIOD),
        "slash" | "/" => u32::from(VK_OEM_2),
        "backslash" | "\\" => u32::from(VK_OEM_5),
        "semicolon" | ";" => u32::from(VK_OEM_1),
        "apostrophe" | "quote" | "'" => u32::from(VK_OEM_7),
        "grave" | "backquote" | "`" => u32::from(VK_OEM_3),
        "lbracket" | "[" => u32::from(VK_OEM_4),
        "rbracket" | "]" => u32::from(VK_OEM_6),
        _ => {
            let bytes = lower.as_bytes();
            if bytes.len() == 1 && bytes[0].is_ascii_alphanumeric() {
                u32::from(bytes[0].to_ascii_uppercase())
            } else if let Some(num_str) = lower.strip_prefix('f')
                && !num_str.starts_with('0')
                && let Ok(n) = num_str.parse::<u32>()
                && (1..=24).contains(&n)
            {
                u32::from(VK_F1) + n - 1
            } else {
                return Err(NianovaError::InvalidInput(format!(
                    "unsupported hotkey key {raw_key:?}"
                )));
            }
        }
    };

    let mut mods: u32 = 0;
    if spec.ctrl {
        mods |= MOD_CONTROL;
    }
    if spec.alt {
        mods |= MOD_ALT;
    }
    if spec.shift {
        mods |= MOD_SHIFT;
    }
    if spec.meta {
        mods |= MOD_WIN;
    }

    // FNV-1a fold into 1..=0xBFFF (non-zero, inside RegisterHotKey's allowed id range).
    let mut hash: u32 = 0x811c_9dc5;
    for byte in mods.to_le_bytes().into_iter().chain(vk.to_le_bytes()) {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let id = (hash % 0xBFFF) + 1;

    Ok(NativeHotkey { mods, vk, id })
}

/// Manages OS-level global hotkeys on the UI/event-loop thread.
///
/// Bound to the thread that creates it (`!Send`/`!Sync`); the owning thread's message pump
/// delivers `WM_HOTKEY` to the hidden window.
pub struct GlobalHotkeyBackend {
    hwnd: HWND,
    registered: RefCell<HashSet<u32>>,
    _not_send: PhantomData<Rc<()>>,
}

impl GlobalHotkeyBackend {
    /// Creates a hidden top-level message window for global hotkey notifications.
    pub fn new() -> Result<Self> {
        // SAFETY: GetModuleHandleW(NULL) returns the current executable's module handle.
        let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
        if hinstance.is_null() {
            return Err(NianovaError::Platform(format!(
                "GetModuleHandleW failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let class_w = wide_nul(HOTKEY_CLASS_NAME)?;
        // SAFETY: WNDCLASSEXW is zero-initializable; all pointers outlive RegisterClassExW.
        let mut wc: WNDCLASSEXW = unsafe { std::mem::zeroed() };
        wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(hotkey_wnd_proc);
        wc.hInstance = hinstance;
        wc.lpszClassName = class_w.as_ptr();
        // SAFETY: registering a process-local window class.
        let atom = unsafe { RegisterClassExW(&wc) };
        if atom == 0 {
            // SAFETY: retrieving thread's last error after RegisterClassExW failed.
            let err = unsafe { GetLastError() };
            if err != ERROR_CLASS_ALREADY_EXISTS {
                return Err(NianovaError::Platform(format!(
                    "RegisterClassExW for hotkey window failed with error {err}"
                )));
            }
        }

        // Hidden (never shown, no WS_VISIBLE), non-message-only top-level window.
        // SAFETY: class is registered and string buffers stay alive for the call.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_w.as_ptr(),
                class_w.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(NianovaError::Platform(format!(
                "CreateWindowExW for hotkey window failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        Ok(Self {
            hwnd,
            registered: RefCell::new(HashSet::new()),
            _not_send: PhantomData,
        })
    }

    /// Registers `spec` with the OS and returns its numeric hotkey ID.
    pub fn register(&self, spec: &HotkeySpec) -> Result<u32> {
        let native = hotkey_spec_to_native(spec)?;
        if self.registered.borrow().contains(&native.id) {
            return Ok(native.id);
        }
        // SAFETY: `self.hwnd` is owned by this instance on the current thread.
        let ok = unsafe {
            RegisterHotKey(
                self.hwnd,
                native.id as i32,
                native.mods | MOD_NOREPEAT,
                native.vk,
            )
        };
        if ok == 0 {
            return Err(NianovaError::Platform(format!(
                "failed to register hotkey {}: {}",
                spec.display(),
                std::io::Error::last_os_error()
            )));
        }
        self.registered.borrow_mut().insert(native.id);
        Ok(native.id)
    }

    /// Unregisters `spec` from the OS.
    pub fn unregister(&self, spec: &HotkeySpec) -> Result<()> {
        let native = hotkey_spec_to_native(spec)?;
        // SAFETY: `self.hwnd` is owned by this instance on the current thread.
        let ok = unsafe { UnregisterHotKey(self.hwnd, native.id as i32) };
        if ok == 0 {
            return Err(NianovaError::Platform(format!(
                "failed to unregister hotkey {}: {}",
                spec.display(),
                std::io::Error::last_os_error()
            )));
        }
        self.registered.borrow_mut().remove(&native.id);
        Ok(())
    }

    /// Replaces the hotkey event forwarder receiving `WM_HOTKEY` presses.
    pub fn set_event_handler(tx: Sender<HotkeyEvent>) {
        let mut guard = event_sender_slot()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some(tx);
    }
}

impl Drop for GlobalHotkeyBackend {
    fn drop(&mut self) {
        for id in self.registered.borrow().iter() {
            // SAFETY: unregister hotkeys registered by this HWND before destroying it.
            unsafe {
                let _ = UnregisterHotKey(self.hwnd, *id as i32);
            }
        }
        self.registered.borrow_mut().clear();
        // SAFETY: `self.hwnd` was created by `CreateWindowExW` on this thread and is destroyed once.
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}

fn wide_nul(s: &str) -> Result<Vec<u16>> {
    if s.contains('\0') {
        return Err(NianovaError::InvalidInput(format!(
            "string contains embedded NUL: {s:?}"
        )));
    }
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

unsafe extern "system" fn hotkey_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_HOTKEY {
        let guard = event_sender_slot()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(tx) = guard.as_ref() {
            let _ = tx.try_send(HotkeyEvent {
                id: wparam as u32,
                pressed: true,
            });
        }
        return 0;
    }
    // SAFETY: standard default window procedure for messages we do not handle.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

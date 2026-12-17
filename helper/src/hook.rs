//! Low-level keyboard hook: reports the hold-to-talk key's press and release (which
//! `RegisterHotKey` cannot) and, while a draft awaits review, takes Enter and Escape.

use std::sync::atomic::{AtomicBool, AtomicU16, Ordering::SeqCst};
use std::sync::mpsc::Sender;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_LSHIFT, VK_RCONTROL, VK_RETURN, VK_RSHIFT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, SetWindowsHookExW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_SYSKEYDOWN,
};

use crate::Ev;

/// A key that can be held to talk.
#[derive(Clone, Copy, Debug)]
pub struct Trigger {
    /// Value of `--trigger` and of the plugin's setting.
    pub name: &'static str,
    pub vk: u16,
    /// A modifier keeps its normal role in chords (Right Ctrl+C still copies): it passes
    /// through, and another key pressed right after it means a chord, not a request.
    /// Any other key is taken over entirely: its presses never reach apps.
    pub modifier: bool,
}

const fn key(name: &'static str, vk: u16, modifier: bool) -> Trigger {
    Trigger { name, vk, modifier }
}

/// Keys offered as the shortcut. Alt and Win are left out: releasing them alone opens
/// menus and the Start menu.
pub const TRIGGERS: &[Trigger] = &[
    key("rctrl", VK_RCONTROL, true),
    key("capslock", 0x14, false),
    key("scrolllock", 0x91, false),
    key("pause", 0x13, false),
    key("apps", 0x5D, false),
    key("f13", 0x7C, false),
    key("f14", 0x7D, false),
    key("f15", 0x7E, false),
    key("f16", 0x7F, false),
    key("f17", 0x80, false),
    key("f18", 0x81, false),
    key("f19", 0x82, false),
    key("f20", 0x83, false),
    key("f21", 0x84, false),
    key("f22", 0x85, false),
    key("f23", 0x86, false),
    key("f24", 0x87, false),
];

pub fn trigger(name: &str) -> Option<Trigger> {
    TRIGGERS.iter().copied().find(|t| t.name.eq_ignore_ascii_case(name))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// The trigger went down (not an autorepeat).
    TriggerDown,
    /// The trigger went up.
    TriggerUp,
    /// Shift went down while the trigger is held: plain dictation instead of asking.
    DictateDown,
    /// Another key went down while a modifier trigger is held: the user is typing a chord.
    Other,
    /// Enter while a draft awaits review (swallowed).
    Enter,
    /// Escape while a draft awaits review or a request is being worked on (swallowed).
    Escape,
}

/// Set while a draft awaits review and the overlay is not focused: Enter/Escape belong to it.
pub static REVIEW_KEYS: AtomicBool = AtomicBool::new(false);
/// Set while a request is transcribed or researched: Escape cancels it.
pub static ESCAPE_CANCELS: AtomicBool = AtomicBool::new(false);

static TX: OnceLock<Sender<Ev>> = OnceLock::new();
static TRIGGER_VK: AtomicU16 = AtomicU16::new(VK_RCONTROL);
static TRIGGER_MODIFIER: AtomicBool = AtomicBool::new(true);
static TRIGGER_HELD: AtomicBool = AtomicBool::new(false);
static SHIFT_HELD: AtomicBool = AtomicBool::new(false);

fn send(key: Key) {
    if let Some(tx) = TX.get() {
        let _ = tx.send(Ev::Key(key));
    }
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        // Our own SendInput (paste, copy) must not drive the state machine. Other injected
        // input (key remappers, automation) does.
        if info.dwExtraInfo != crate::win::INPUT_TAG {
            let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let vk = info.vkCode as u16;
            if vk == TRIGGER_VK.load(SeqCst) {
                if down {
                    if !TRIGGER_HELD.swap(true, SeqCst) {
                        send(Key::TriggerDown);
                    }
                } else {
                    TRIGGER_HELD.store(false, SeqCst);
                    send(Key::TriggerUp);
                }
                if !TRIGGER_MODIFIER.load(SeqCst) {
                    return 1;
                }
            } else if vk == VK_LSHIFT || vk == VK_RSHIFT {
                if !down {
                    SHIFT_HELD.store(false, SeqCst);
                } else if !SHIFT_HELD.swap(true, SeqCst) && TRIGGER_HELD.load(SeqCst) {
                    send(Key::DictateDown);
                }
            } else if down {
                if !TRIGGER_HELD.load(SeqCst) {
                    let review = REVIEW_KEYS.load(SeqCst);
                    if vk == VK_RETURN && review {
                        send(Key::Enter);
                        return 1;
                    }
                    if vk == VK_ESCAPE && (review || ESCAPE_CANCELS.load(SeqCst)) {
                        send(Key::Escape);
                        return 1;
                    }
                }
                if TRIGGER_HELD.load(SeqCst) && TRIGGER_MODIFIER.load(SeqCst) {
                    send(Key::Other);
                }
            }
        }
    }
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// Installs the hook for `trigger` on its own message-loop thread.
pub fn start(tx: Sender<Ev>, trigger: Trigger) {
    let _ = TX.set(tx);
    TRIGGER_VK.store(trigger.vk, SeqCst);
    TRIGGER_MODIFIER.store(trigger.modifier, SeqCst);
    std::thread::Builder::new()
        .name("keyboard-hook".into())
        .spawn(|| unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), module, 0);
            if hook.is_null() {
                crate::log("SetWindowsHookExW(WH_KEYBOARD_LL) failed; the shortcut is unavailable");
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
        })
        .expect("spawn keyboard hook");
}

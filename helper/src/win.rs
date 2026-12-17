//! Win32 plumbing: the focused window, clipboard round trips, synthesized keys and
//! placement of the overlay without taking focus.

use std::ffi::c_void;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, ERROR_ALREADY_EXISTS, HANDLE, HWND, POINT, RECT,
};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, CreateRoundRectRgn, GetMonitorInfoW, MonitorFromWindow, SetWindowRgn, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_CONTROL,
    VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetClientRect, GetForegroundWindow, GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW,
    SetWindowPos, ShowWindowAsync, GWL_EXSTYLE, HWND_TOPMOST, LWA_ALPHA, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};

const CF_UNICODETEXT: u32 = 13;
/// `dwExtraInfo` of the keys we synthesize, so the hook can tell them apart.
pub const INPUT_TAG: usize = 0x5157_4B31;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn hwnd(raw: isize) -> HWND {
    raw as HWND
}

/// False when another helper keeps holding the hotkey. Waits a few seconds first: on a
/// plugin reload the previous helper is still exiting when the new one starts.
pub fn claim_single_instance() -> bool {
    let name = wide("Local\\tern-quickwrite-helper");
    for _ in 0..30 {
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return false;
        }
        if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            // The handle lives as long as the process.
            return true;
        }
        unsafe { CloseHandle(handle) };
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Puts `child` in a job that ends it when this process ends, however that happens.
pub fn kill_with_this_process(child: &std::process::Child) {
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            std::mem::size_of_val(&info) as u32,
        );
        // The job handle stays open until this process exits.
        AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE);
    }
}

/// The window keyboard input went to when a request started.
#[derive(Clone, Debug, Default)]
pub struct Target {
    pub hwnd: isize,
    /// Lower-case executable file name.
    pub exe: String,
    pub title: String,
    pub class: String,
}

impl Target {
    pub fn is_tern(&self) -> bool {
        self.exe == "tern.exe"
    }

    pub fn is_terminal(&self) -> bool {
        const EXES: &[&str] = &[
            "tern.exe",
            "windowsterminal.exe",
            "openconsole.exe",
            "conhost.exe",
            "cmd.exe",
            "powershell.exe",
            "pwsh.exe",
            "wezterm-gui.exe",
            "alacritty.exe",
            "mintty.exe",
            "kitty.exe",
            "warp.exe",
            "tabby.exe",
            "hyper.exe",
            "rio.exe",
            "ghostty.exe",
        ];
        EXES.contains(&self.exe.as_str())
            || matches!(
                self.class.as_str(),
                "ConsoleWindowClass" | "CASCADIA_HOSTING_WINDOW_CLASS"
            )
    }
}

pub fn foreground() -> Target {
    unsafe {
        let h = GetForegroundWindow();
        if h.is_null() {
            return Target::default();
        }
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
        let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        let n = GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32);
        let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);

        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &mut pid);
        let mut exe = String::new();
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if !process.is_null() {
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0 {
                let path = String::from_utf16_lossy(&buf[..len as usize]);
                exe = path.rsplit(['\\', '/']).next().unwrap_or_default().to_lowercase();
            }
            CloseHandle(process);
        }
        Target {
            hwnd: h as isize,
            exe,
            title,
            class,
        }
    }
}

pub fn key_down(vk: VIRTUAL_KEY) -> bool {
    (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0
}

/// Synthesized Ctrl+V must not combine with modifiers the user still holds.
fn wait_modifiers_released(timeout: Duration) {
    let end = Instant::now() + timeout;
    while [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(key_down)
        && Instant::now() < end
    {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn key_input(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: INPUT_TAG,
            },
        },
    }
}

/// Ctrl+`key` (an ASCII letter's virtual key).
fn send_ctrl(key: u8) {
    let vk = key as VIRTUAL_KEY;
    let inputs = [
        key_input(VK_CONTROL, false),
        key_input(vk, false),
        key_input(vk, true),
        key_input(VK_CONTROL, true),
    ];
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
}

struct Clipboard;

impl Clipboard {
    fn open() -> Option<Clipboard> {
        for _ in 0..20 {
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return Some(Clipboard);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        None
    }

    fn text(&self) -> Option<String> {
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                return None;
            }
            let data = GetClipboardData(CF_UNICODETEXT);
            if data.is_null() {
                return None;
            }
            let ptr = GlobalLock(data) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            GlobalUnlock(data);
            Some(text)
        }
    }

    /// Replaces the clipboard with `text`, or empties it for `None`. Our transient
    /// contents are kept out of clipboard history and clipboard managers.
    fn replace(&self, text: Option<&str>, transient: bool) {
        unsafe {
            EmptyClipboard();
            let Some(text) = text else { return };
            let utf16 = wide(text);
            let bytes = utf16.len() * 2;
            let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if mem.is_null() {
                return;
            }
            let dst = GlobalLock(mem) as *mut u16;
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
            GlobalUnlock(mem);
            if SetClipboardData(CF_UNICODETEXT, mem).is_null() {
                GlobalFree(mem);
            }
            if transient {
                for name in [
                    "ExcludeClipboardContentFromMonitorProcessing",
                    "CanIncludeInClipboardHistory",
                ] {
                    let format = RegisterClipboardFormatW(wide(name).as_ptr());
                    let mem = GlobalAlloc(GMEM_MOVEABLE, 4);
                    if !mem.is_null() {
                        // A zero DWORD: "no" for CanIncludeInClipboardHistory; any data excludes for the other.
                        *(GlobalLock(mem) as *mut u32) = 0;
                        GlobalUnlock(mem);
                        if SetClipboardData(format, mem).is_null() {
                            GlobalFree(mem);
                        }
                    }
                }
            }
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

fn clipboard_text() -> Option<String> {
    Clipboard::open()?.text()
}

fn set_clipboard(text: Option<&str>, transient: bool) -> bool {
    match Clipboard::open() {
        Some(cb) => {
            cb.replace(text, transient);
            true
        }
        None => false,
    }
}

/// Brings `target` back to the foreground (after the overlay took focus for editing).
pub fn focus(target: isize) {
    unsafe {
        if GetForegroundWindow() as isize != target {
            SetForegroundWindow(hwnd(target));
            std::thread::sleep(Duration::from_millis(60));
        }
    }
}

/// Pastes `text` into the focused control of `target`, then restores the user's
/// clipboard text (non-text clipboard contents are not preserved).
pub fn paste(target: &Target, text: &str) -> Result<(), String> {
    wait_modifiers_released(Duration::from_millis(1500));
    let previous = clipboard_text();
    if !set_clipboard(Some(text), true) {
        return Err("the clipboard is busy".into());
    }
    focus(target.hwnd);
    send_ctrl(b'V');
    // Apps read the clipboard while handling the keystroke, some of them asynchronously.
    std::thread::sleep(Duration::from_millis(400));
    set_clipboard(previous.as_deref(), false);
    Ok(())
}

/// Copies the target's selection with Ctrl+C, restoring the clipboard afterwards.
/// Returns `None` when nothing was copied. Never call for terminals (Ctrl+C interrupts).
pub fn copy_selection() -> Option<String> {
    wait_modifiers_released(Duration::from_millis(1500));
    let previous = clipboard_text();
    let before = unsafe { GetClipboardSequenceNumber() };
    send_ctrl(b'C');
    let end = Instant::now() + Duration::from_millis(350);
    while unsafe { GetClipboardSequenceNumber() } == before {
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(30));
    let selection = clipboard_text();
    set_clipboard(previous.as_deref(), false);
    selection.filter(|s| !s.trim().is_empty())
}

/// Styles the overlay as a non-activating, topmost, layered (fadeable) tool window and hides it.
pub fn init_overlay(overlay: isize) {
    unsafe {
        let h = hwnd(overlay);
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        let ex = (ex | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED) & !WS_EX_APPWINDOW;
        SetWindowLongPtrW(h, GWL_EXSTYLE, ex as isize);
        set_alpha(overlay, 255);
        ShowWindowAsync(h, SW_HIDE);
    }
}

/// Bumped by every show and hide; a running animation stops as soon as it is stale.
static ANIMATION: AtomicU64 = AtomicU64::new(0);
/// Whether the overlay is (or is becoming) visible; false while it fades out.
static SHOWN: AtomicBool = AtomicBool::new(false);
const APPEAR: Duration = Duration::from_millis(120);
const DISAPPEAR: Duration = Duration::from_millis(170);
/// How far (logical px) the overlay slides while it fades.
const SLIDE: f32 = 10.0;

fn set_alpha(overlay: isize, alpha: u8) {
    unsafe { SetLayeredWindowAttributes(hwnd(overlay), 0, alpha, LWA_ALPHA) };
}

fn move_to(overlay: isize, x: i32, y: i32) {
    unsafe {
        SetWindowPos(
            hwnd(overlay),
            std::ptr::null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

/// Calls `step(t)` for t rising to 1 at ~120 Hz on its own thread while `generation` is
/// current, then `done` if it still is.
fn animate(
    generation: u64,
    duration: Duration,
    step: impl Fn(f32) + Send + 'static,
    done: impl FnOnce() + Send + 'static,
) {
    std::thread::spawn(move || {
        let start = Instant::now();
        loop {
            if ANIMATION.load(SeqCst) != generation {
                return;
            }
            let t = (start.elapsed().as_secs_f32() / duration.as_secs_f32()).min(1.0);
            step(t);
            if t >= 1.0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        if ANIMATION.load(SeqCst) == generation {
            done();
        }
    });
}

fn monitor_scale(monitor: windows_sys::Win32::Graphics::Gdi::HMONITOR) -> f32 {
    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    dpi_x as f32 / 96.0
}

/// While editing, the overlay must take keyboard focus; otherwise it must never.
pub fn set_activatable(overlay: isize, activatable: bool) {
    unsafe {
        let h = hwnd(overlay);
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        let ex = if activatable {
            ex & !WS_EX_NOACTIVATE
        } else {
            ex | WS_EX_NOACTIVATE
        };
        SetWindowLongPtrW(h, GWL_EXSTYLE, ex as isize);
        if activatable {
            SetForegroundWindow(h);
        }
    }
}

/// Shows the overlay (logical size `w`×`h`, clipped to corners of logical `radius`) at the
/// bottom centre of `near`'s monitor, without activating it; a hidden overlay fades and
/// slides in. Synchronous, so the UI thread already has the new size when it paints the
/// new view (the UI thread never waits on the caller).
pub fn show_overlay(overlay: isize, near: isize, w: f32, h: f32, radius: f32) {
    let generation = ANIMATION.fetch_add(1, SeqCst) + 1;
    unsafe {
        let near = if near != 0 { hwnd(near) } else { GetForegroundWindow() };
        let monitor = MonitorFromWindow(near, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return;
        }
        let scale = monitor_scale(monitor);
        let (pw, ph) = ((w * scale).round() as i32, (h * scale).round() as i32);
        let work = info.rcWork;
        let x = work.left + (work.right - work.left - pw) / 2;
        let y = work.bottom - ph - (36.0 * scale) as i32;
        let diameter = (2.0 * radius * scale).round() as i32;
        // Clip to the client area: the undecorated window still has a thin frame (a 1px
        // white line at the top on Windows 10) that egui never paints.
        let (left, top, right, bottom) = frame_insets(hwnd(overlay));
        let region = CreateRoundRectRgn(left, top, pw - right + 1, ph - bottom + 1, diameter, diameter);
        // The system owns the region once it is set.
        SetWindowRgn(hwnd(overlay), region, 1);
        if SHOWN.swap(true, SeqCst) {
            // Already up (or appearing): settle at the new size and place at once.
            set_alpha(overlay, 255);
            SetWindowPos(
                hwnd(overlay),
                HWND_TOPMOST,
                x,
                y,
                pw,
                ph,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            return;
        }
        let slide = SLIDE * scale;
        set_alpha(overlay, 0);
        SetWindowPos(
            hwnd(overlay),
            HWND_TOPMOST,
            x,
            y + slide as i32,
            pw,
            ph,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        animate(
            generation,
            APPEAR,
            move |t| {
                let eased = 1.0 - (1.0 - t).powi(3);
                set_alpha(overlay, (255.0 * eased) as u8);
                move_to(overlay, x, y + (slide * (1.0 - eased)) as i32);
            },
            || {},
        );
    }
}

/// Thickness of the non-client frame on each side (left, top, right, bottom); it does not
/// depend on the window's size.
unsafe fn frame_insets(h: HWND) -> (i32, i32, i32, i32) {
    let (mut window, mut client) = unsafe { (std::mem::zeroed::<RECT>(), std::mem::zeroed::<RECT>()) };
    let mut origin = POINT { x: 0, y: 0 };
    unsafe {
        if GetWindowRect(h, &mut window) == 0
            || GetClientRect(h, &mut client) == 0
            || ClientToScreen(h, &mut origin) == 0
        {
            return (0, 0, 0, 0);
        }
    }
    let left = origin.x - window.left;
    let top = origin.y - window.top;
    let right = (window.right - window.left) - left - client.right;
    let bottom = (window.bottom - window.top) - top - client.bottom;
    (left.max(0), top.max(0), right.max(0), bottom.max(0))
}

/// Fades the overlay out while it slides down, then hides it. No-op when already hidden
/// or fading out (a second hide must not restart or cut short the running fade).
pub fn hide_overlay(overlay: isize) {
    if !SHOWN.swap(false, SeqCst) {
        return;
    }
    let generation = ANIMATION.fetch_add(1, SeqCst) + 1;
    let h = hwnd(overlay);
    let (mut rect, mut from, mut flags) = (unsafe { std::mem::zeroed::<RECT>() }, 255u8, 0u32);
    unsafe {
        GetWindowRect(h, &mut rect);
        // An appear animation may have been cut short: fade from where it got to.
        if GetLayeredWindowAttributes(h, std::ptr::null_mut(), &mut from, &mut flags) == 0 || flags & LWA_ALPHA == 0 {
            from = 255;
        }
    }
    let slide = SLIDE * monitor_scale(unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) });
    animate(
        generation,
        DISAPPEAR,
        move |t| {
            let eased = t * t;
            set_alpha(overlay, (from as f32 * (1.0 - eased)) as u8);
            move_to(overlay, rect.left, rect.top + (slide * eased) as i32);
        },
        move || unsafe {
            ShowWindowAsync(hwnd(overlay), SW_HIDE);
        },
    );
}

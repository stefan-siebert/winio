//! What keeps an application resident without a window: a notification-area
//! icon and a system-wide hotkey. Both receive their messages through a
//! hidden top-level window of their own (not message-only: those miss the
//! `TaskbarCreated` broadcast an icon needs after Explorer restarts).

use std::{
    cell::Cell,
    pin::pin,
    ptr::{null, null_mut},
    sync::OnceLock,
};

use futures_util::future::{Either, select};
use compio_log::warn;
use widestring::u16cstr;
use windows_core::HRESULT;
use windows_sys::Win32::{
    Foundation::{CloseHandle, E_INVALIDARG, ERROR_ALREADY_EXISTS, GetLastError, HWND, POINT},
    System::Threading::CreateMutexW,
    UI::{
        Input::KeyboardAndMouse::{
            MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
            UnregisterHotKey, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME,
            VK_INSERT, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP,
        },
        Shell::{
            NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
            NIM_SETVERSION, NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
            Shell_NotifyIconW,
        },
        WindowsAndMessaging::{
            AllowSetForegroundWindow, FindWindowW, GetCursorPos, GetSystemMetrics,
            GetWindowThreadProcessId, SetWindowTextW, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR,
            LR_SHARED, LoadIconW, LoadImageW, PostMessageW, RegisterWindowMessageW,
            SM_CXSMICON, SM_CYSMICON, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_RIGHTBUTTON,
            TrackPopupMenuEx, WM_APP, WM_CONTEXTMENU, WM_HOTKEY, WM_NULL, WS_EX_TOOLWINDOW,
        },
    },
};
use winio_handle::AsWindow;
use winio_ui_windows_common::get_current_module_handle;

use crate::{
    Error, Result,
    menu::{OwnedMenu, set_menu_owner},
    widgets::window::{Widget, window_class_name},

};

const WM_TRAY: u32 = WM_APP + 0x7E1;
const TRAY_ID: u32 = 1;
/// `NIN_SELECT | NINF_KEY`; windows-sys has no constant for it.
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

fn hidden_window() -> Result<Widget> {
    Widget::new(window_class_name(), 0, WS_EX_TOOLWINDOW, null_mut())
}

fn hwnd_of(w: &Widget) -> HWND {
    w.as_window().as_win32()
}

fn taskbar_created() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(u16cstr!("TaskbarCreated").as_ptr()) })
}

/// What happened to a [`TrayIcon`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconAction {
    /// Clicked, or selected from the keyboard.
    Activate,
    /// Right-clicked, or Shift+F10/the menu key on it.
    ContextMenu,
}

/// An icon in the notification area. It is a menu container: items added as
/// its children form the menu [`TrayIcon::popup`] shows.
#[derive(Debug)]
pub struct TrayIcon {
    handle: Widget,
    menu: OwnedMenu,
    icon: HICON,
    tip: Vec<u16>,
    /// Where the last event happened, in screen pixels: the menu opens there.
    anchor: Cell<(i32, i32)>,
}

impl TrayIcon {
    /// Shows the icon at once, with the executable's first icon resource
    /// (id 1), else the stock application icon.
    pub fn new() -> Result<Self> {
        let handle = hidden_window()?;
        let menu = OwnedMenu::new_popup()?;
        set_menu_owner(&menu, hwnd_of(&handle));
        let icon = unsafe {
            let own = LoadImageW(
                get_current_module_handle(),
                1 as _,
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR | LR_SHARED,
            );
            if own.is_null() {
                LoadIconW(null_mut(), IDI_APPLICATION)
            } else {
                own
            }
        };
        let this = Self {
            handle,
            menu,
            icon,
            tip: vec![],
            anchor: Cell::new((0, 0)),
        };
        this.add()?;
        Ok(this)
    }

    fn data(&self) -> NOTIFYICONDATAW {
        let mut d: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        d.cbSize = size_of::<NOTIFYICONDATAW>() as _;
        d.hWnd = hwnd_of(&self.handle);
        d.uID = TRAY_ID;
        d.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        d.uCallbackMessage = WM_TRAY;
        d.hIcon = self.icon;
        let n = self.tip.len().min(d.szTip.len() - 1);
        d.szTip[..n].copy_from_slice(&self.tip[..n]);
        d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        d
    }

    fn add(&self) -> Result<()> {
        let d = self.data();
        unsafe {
            if Shell_NotifyIconW(NIM_ADD, &d) == 0 {
                return Err(Error::from_thread());
            }
            Shell_NotifyIconW(NIM_SETVERSION, &d);
        }
        Ok(())
    }

    pub fn tooltip(&self) -> Result<String> {
        Ok(String::from_utf16_lossy(&self.tip))
    }

    pub fn set_tooltip(&mut self, s: impl AsRef<str>) -> Result<()> {
        self.tip = s.as_ref().encode_utf16().collect();
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data()) };
        Ok(())
    }

    /// Whether something shows the icon: the shell's notification area
    /// always exists.
    pub fn is_hosted(&self) -> bool {
        true
    }

    /// Waits for the next click or menu request. Re-adds the icon whenever
    /// the taskbar is recreated (Explorer restarted) on the way.
    pub async fn wait_action(&self) -> TrayIconAction {
        let hwnd = hwnd_of(&self.handle);
        loop {
            let tray = pin!(self.handle.wait(WM_TRAY));
            let recreated = pin!(unsafe { crate::runtime::wait(hwnd, taskbar_created()) });
            match select(tray, recreated).await {
                Either::Left((msg, _)) => {
                    let event = (msg.lparam() & 0xFFFF) as u32;
                    let wparam = msg.wparam();
                    let anchor = (
                        (wparam & 0xFFFF) as u16 as i16 as i32,
                        ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32,
                    );
                    match event {
                        NIN_SELECT | NIN_KEYSELECT => {
                            self.anchor.set(anchor);
                            return TrayIconAction::Activate;
                        }
                        WM_CONTEXTMENU => {
                            self.anchor.set(anchor);
                            return TrayIconAction::ContextMenu;
                        }
                        _ => {}
                    }
                }
                Either::Right(_) => {
                    if let Err(e) = self.add() {
                        warn!("re-adding the tray icon: {e:?}");
                    }
                }
            }
        }
    }

    /// Shows the menu where the last event happened (at the cursor if
    /// there was none). Returns when it closes.
    pub fn popup(&self) -> Result<()> {
        let hwnd = hwnd_of(&self.handle);
        let (mut x, mut y) = self.anchor.get();
        if (x, y) == (0, 0) {
            let mut pt = POINT { x: 0, y: 0 };
            unsafe { GetCursorPos(&mut pt) };
            (x, y) = (pt.x, pt.y);
        }
        unsafe {
            // Without the foreground the menu would not close when clicking
            // elsewhere; the WM_NULL afterwards is the documented companion.
            SetForegroundWindow(hwnd);
            TrackPopupMenuEx(
                self.menu.0,
                TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                x,
                y,
                hwnd,
                null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
        }
        Ok(())
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe { Shell_NotifyIconW(NIM_DELETE, &self.data()) };
    }
}

winio_handle::impl_as_menu_container!(TrayIcon, menu);

/// A system-wide hotkey, registered while this value lives.
#[derive(Debug)]
pub struct GlobalHotkey {
    handle: Widget,
}

impl GlobalHotkey {
    /// Registers `accel`, e.g. `"Ctrl+Alt+Space"` or `"Win+Shift+F"`:
    /// modifiers `Ctrl`, `Alt`, `Shift`, `Win`/`Super`/`Meta`, then one key
    /// (a letter, a digit, `F1`–`F24`, `Space`, `Enter`, `Tab`, `Esc`,
    /// `Backspace`, `Insert`, `Delete`, `Home`, `End`, `PageUp`, `PageDown`
    /// or an arrow). Fails if the text does not parse or another program
    /// holds the combination.
    pub fn new(accel: &str) -> Result<Self> {
        let (mods, vk) =
            parse_accel(accel).ok_or_else(|| Error::from_hresult(HRESULT(E_INVALIDARG)))?;
        let handle = hidden_window()?;
        if unsafe { RegisterHotKey(hwnd_of(&handle), 1, mods | MOD_NOREPEAT, vk) } == 0 {
            return Err(Error::from_thread());
        }
        Ok(Self { handle })
    }

    /// Waits until the combination is pressed.
    pub async fn wait(&self) {
        self.handle.wait(WM_HOTKEY).await;
    }
}

impl Drop for GlobalHotkey {
    fn drop(&mut self) {
        unsafe { UnregisterHotKey(hwnd_of(&self.handle), 1) };
    }
}

fn parse_accel(accel: &str) -> Option<(u32, u32)> {
    let parts: Vec<&str> = accel.split('+').map(str::trim).collect();
    let (key, mods) = parts.split_last()?;
    let mut m = 0;
    for part in mods {
        m |= match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => MOD_CONTROL,
            "alt" => MOD_ALT,
            "shift" => MOD_SHIFT,
            "win" | "super" | "meta" | "logo" => MOD_WIN,
            _ => return None,
        };
    }
    let k = key.to_ascii_lowercase();
    let vk = match k.as_str() {
        "space" => VK_SPACE,
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "esc" | "escape" => VK_ESCAPE,
        "backspace" => VK_BACK,
        "insert" => VK_INSERT,
        "delete" | "del" => VK_DELETE,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        _ => {
            let mut chars = k.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_alphanumeric() => {
                    return Some((m, c.to_ascii_uppercase() as u32));
                }
                (Some('f'), Some(_)) => {
                    let n: u16 = k[1..].parse().ok()?;
                    if !(1..=24).contains(&n) {
                        return None;
                    }
                    VK_F1 + n - 1
                }
                _ => return None,
            }
        }
    };
    Some((m, vk as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accelerators_parse() {
        assert_eq!(
            parse_accel("Ctrl+Alt+Space"),
            Some((MOD_CONTROL | MOD_ALT, VK_SPACE as u32))
        );
        assert_eq!(parse_accel("win+shift+f"), Some((MOD_WIN | MOD_SHIFT, 'F' as u32)));
        assert_eq!(parse_accel("Alt+F12"), Some((MOD_ALT, (VK_F1 + 11) as u32)));
        assert_eq!(parse_accel("Ctrl+7"), Some((MOD_CONTROL, '7' as u32)));
        assert_eq!(parse_accel("Hyper+A"), None);
        assert_eq!(parse_accel("Ctrl+F25"), None);
        assert_eq!(parse_accel(""), None);
    }
}

/// One process per application id and session: a named mutex says who is
/// first, and a hidden window titled after the id is how a later instance
/// reaches it.
#[derive(Debug)]
pub struct SingleInstance {
    /// The primary's receiving window; `None` in a second instance.
    handle: Option<Widget>,
    id: Vec<u16>,
}

fn activate_message() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe {
        RegisterWindowMessageW(u16cstr!("winio-single-instance-activate").as_ptr())
    })
}

impl SingleInstance {
    pub fn new(id: &str) -> Result<Self> {
        let title: Vec<u16> = format!("winio-instance:{id}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mutex_name: Vec<u16> = format!("Local\\winio-instance:{id}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // Held for the life of the process; the system releases it at exit.
        let mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
        if mutex.is_null() {
            return Err(Error::from_thread());
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe { CloseHandle(mutex) };
            return Ok(Self {
                handle: None,
                id: title,
            });
        }
        let handle = hidden_window()?;
        unsafe { SetWindowTextW(hwnd_of(&handle), title.as_ptr()) };
        Ok(Self {
            handle: Some(handle),
            id: title,
        })
    }

    pub fn is_primary(&self) -> bool {
        self.handle.is_some()
    }

    /// From a second instance: ask the first to show itself, lending it the
    /// right to take the foreground this process got from being launched.
    pub fn activate_primary(&self) -> Result<()> {
        let target =
            unsafe { FindWindowW(window_class_name(), self.id.as_ptr()) };
        if target.is_null() {
            return Err(Error::from_thread());
        }
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(target, &mut pid);
            AllowSetForegroundWindow(pid);
            PostMessageW(target, activate_message(), 0, 0);
        }
        Ok(())
    }

    /// In the first instance: waits until a later one asks it to show.
    pub async fn wait_activated(&self) {
        match &self.handle {
            Some(h) => {
                h.wait(activate_message()).await;
            }
            None => std::future::pending().await,
        }
    }
}

//! Finding the game window. Only window handles and the process id are used (no process access).

use crate::util::wide;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const GAME_WINDOW_CLASS: &str = "RiotWindowClass";
pub const GAME_WINDOW_TITLE: &str = "League of Legends (TM) Client";

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
    pub width: i32,
    pub height: i32,
}

impl WindowInfo {
    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }
}

fn info(hwnd: HWND) -> WindowInfo {
    unsafe {
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd, &mut buf);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd, &mut r);
        WindowInfo { hwnd: hwnd.0 as isize, pid, title: String::from_utf16_lossy(&buf[..n.max(0) as usize]), width: r.right - r.left, height: r.bottom - r.top }
    }
}

/// The in-game window (exists only while a match is loaded or running).
pub fn find_game_window() -> Option<WindowInfo> {
    unsafe {
        let class = wide(GAME_WINDOW_CLASS);
        let title = wide(GAME_WINDOW_TITLE);
        let hwnd = FindWindowW(PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr())).ok()?;
        if hwnd.0.is_null() {
            return None;
        }
        Some(info(hwnd))
    }
}

/// Visible top-level windows with a title.
pub fn list_windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let v = &mut *(lp.0 as *mut Vec<WindowInfo>);
        if IsWindowVisible(hwnd).as_bool() {
            let i = info(hwnd);
            if !i.title.is_empty() && i.width > 0 {
                v.push(i);
            }
        }
        true.into()
    }
    let mut v: Vec<WindowInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

pub fn find_window_by_title(part: &str) -> Option<WindowInfo> {
    let p = part.to_lowercase();
    list_windows().into_iter().find(|w| w.title.to_lowercase().contains(&p))
}

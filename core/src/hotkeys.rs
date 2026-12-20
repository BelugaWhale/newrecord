//! System-wide hotkeys, no keyboard hooks. Two routes: RegisterHotKey, and Raw Input for when the
//! foreground app turns registered hotkeys off (League does while its window has focus). A press
//! seen by both routes counts once. Raw Input is only on while a game records ([`raw_input_on`]),
//! so outside games newrecord sleeps through every key press.
//!
//! Raw Input is Windows' own way to hand key presses to several programs at once. It only listens:
//! it can't hold back, change or send a key, and it loads nothing into the game, as a keyboard hook could.

use crate::keys::KeyEvent;
use crate::util::now_hns;
use anyhow::{anyhow, Result};
use log::warn;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Mutex, OnceLock};

/// Parses "Ctrl+Shift+F6" into (modifiers, virtual key).
pub fn parse(s: &str) -> Result<(HOT_KEY_MODIFIERS, u32)> {
    let mut mods = MOD_NOREPEAT;
    let mut key = None;
    for part in s.split('+').map(|p| p.trim().to_ascii_uppercase()) {
        match part.as_str() {
            "CTRL" | "CONTROL" => mods |= MOD_CONTROL,
            "ALT" => mods |= MOD_ALT,
            "SHIFT" => mods |= MOD_SHIFT,
            "WIN" => mods |= MOD_WIN,
            p if p.len() >= 2 && p.starts_with('F') && p[1..].parse::<u32>().is_ok() => {
                let n: u32 = p[1..].parse()?;
                if !(1..=24).contains(&n) {
                    return Err(anyhow!("bad key {p}"));
                }
                key = Some(VK_F1.0 as u32 + n - 1);
            }
            p if p.len() == 1 && p.chars().all(|c| c.is_ascii_alphanumeric()) => key = Some(p.as_bytes()[0] as u32),
            "SPACE" => key = Some(VK_SPACE.0 as u32),
            "HOME" => key = Some(VK_HOME.0 as u32),
            "END" => key = Some(VK_END.0 as u32),
            "INSERT" => key = Some(VK_INSERT.0 as u32),
            "PAGEUP" => key = Some(VK_PRIOR.0 as u32),
            "PAGEDOWN" => key = Some(VK_NEXT.0 as u32),
            p => return Err(anyhow!("unknown key {p:?}")),
        }
    }
    Ok((mods, key.ok_or_else(|| anyhow!("no key in {s:?}"))?))
}

/// True when `key` can be registered right now (nobody else holds it).
pub fn is_free(key: &str) -> Result<bool> {
    let (m, vk) = parse(key)?;
    unsafe {
        let ok = RegisterHotKey(None, 0xBEEF, m, vk).is_ok();
        if ok {
            let _ = UnregisterHotKey(None, 0xBEEF);
        }
        Ok(ok)
    }
}

/// Registers `keys` (index = action id) on a background thread and calls `on_press(id)` for each press.
/// Keys that are taken by another program get a warning, and still work through Raw Input while it is on.
pub fn spawn(keys: Vec<String>, on_press: impl Fn(usize) + Send + Sync + 'static) -> Result<()> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    let combos: Vec<Option<(HOT_KEY_MODIFIERS, u32)>> = keys
        .iter()
        .map(|k| match parse(k) {
            Ok(c) => Some(c),
            Err(e) => {
                warn!("hotkey {k}: {e}");
                None
            }
        })
        .collect();
    // One press can arrive by both routes a few ms apart: count it once.
    let last: Arc<Mutex<Vec<Option<Instant>>>> = Arc::new(Mutex::new(vec![None; keys.len()]));
    let on_press = Arc::new(on_press);
    let fire = {
        let last = last.clone();
        move |id: usize| {
            let mut l = last.lock().unwrap();
            if l[id].map(|t| t.elapsed() > Duration::from_millis(400)).unwrap_or(true) {
                l[id] = Some(Instant::now());
                drop(l);
                on_press(id);
            }
        }
    };
    let fire = Arc::new(fire);

    // Raw Input route: the key goes down while exactly the combo's modifiers are held.
    let vks: Vec<u32> = combos.iter().flatten().map(|c| c.1).collect();
    let (f2, c2) = (fire.clone(), combos.clone());
    let watch = spawn_key_watch(vks, move |vk| {
        let held = held_modifiers();
        for (id, c) in c2.iter().enumerate() {
            if let Some((m, k)) = c {
                if *k == vk && (m.0 & !MOD_NOREPEAT.0) == held.0 {
                    f2(id);
                }
            }
        }
    })?;
    std::mem::forget(watch);

    std::thread::Builder::new().name("nr-hotkeys".into()).spawn(move || unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let class = windows::core::w!("newrecord.hotkeys");
        let wc = WNDCLASSW { lpfnWndProc: Some(proc_), hInstance: inst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = match CreateWindowExW(WINDOW_EX_STYLE(0), class, class, WINDOW_STYLE(0), 0, 0, 0, 0, HWND_MESSAGE, None, inst, None) {
            Ok(h) => h,
            Err(e) => {
                warn!("hotkey window: {e}");
                return;
            }
        };
        for (i, c) in combos.iter().enumerate() {
            if let Some((m, vk)) = c {
                if let Err(e) = RegisterHotKey(hwnd, i as i32 + 1, *m, *vk) {
                    warn!("hotkey {} is in use by another program: {e}", keys[i]);
                }
            }
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_HOTKEY {
                fire(msg.wParam.0 - 1);
            }
            DispatchMessageW(&msg);
        }
    })?;
    Ok(())
}

/// Ctrl, Alt, Shift and Win as held right now.
fn held_modifiers() -> HOT_KEY_MODIFIERS {
    let down = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000 != 0 };
    let mut m = HOT_KEY_MODIFIERS(0);
    if down(VK_CONTROL) {
        m |= MOD_CONTROL;
    }
    if down(VK_MENU) {
        m |= MOD_ALT;
    }
    if down(VK_SHIFT) {
        m |= MOD_SHIFT;
    }
    if down(VK_LWIN) || down(VK_RWIN) {
        m |= MOD_WIN;
    }
    m
}

unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

type KeyFn = Box<dyn Fn(KeyEvent) + Send>;
static WATCHERS: Mutex<Vec<(u64, Vec<u32>, KeyFn)>> = Mutex::new(Vec::new());
/// Every key some watch wants (256-bit set), so other keys never take the lock.
static WANTED: [AtomicU64; 4] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
static NEXT_WATCH: AtomicU64 = AtomicU64::new(1);
/// The Raw Input thread's window, once it exists.
static RAW_WINDOW: OnceLock<std::result::Result<isize, String>> = OnceLock::new();
/// Live [`RawInputOn`] guards; Raw Input is registered only while there is one.
static RAW_USERS: AtomicUsize = AtomicUsize::new(0);
const WM_RAW_UPDATE: u32 = WM_APP + 1;

fn set_wanted(watchers: &[(u64, Vec<u32>, KeyFn)]) {
    let mut bits = [0u64; 4];
    for vk in watchers.iter().flat_map(|w| w.1.iter()).filter(|&&vk| vk < 256) {
        bits[(vk >> 6) as usize] |= 1 << (vk & 63);
    }
    for (a, b) in WANTED.iter().zip(bits) {
        a.store(b, SeqCst);
    }
    // The mouse may have come into or out of use.
    if let Some(Ok(h)) = RAW_WINDOW.get() {
        post_update(*h);
    }
}

/// The mouse buttons' virtual keys (left, right, middle, 4, 5), as bits of `WANTED[0]`.
const MOUSE: u64 = 1 << 1 | 1 << 2 | 1 << 4 | 1 << 5 | 1 << 6;

/// Takes a key or mouse button going down or up: keeps `down`, skips auto-repeat, and tells the
/// watches that want this key. Other keys stop here.
fn key_event(down: &mut [u64; 4], vk: u32, is_down: bool, t: i64) {
    if vk >= 256 {
        return;
    }
    let (i, bit) = ((vk >> 6) as usize, 1u64 << (vk & 63));
    if (down[i] & bit != 0) == is_down {
        return;
    }
    down[i] ^= bit;
    if WANTED[i].load(Relaxed) & bit == 0 {
        return;
    }
    // Ctrl, Alt and Shift as the keyboard sent them up to this key.
    let held = |vk: VIRTUAL_KEY| down[0] >> vk.0 & 1 != 0;
    let mods = held(VK_CONTROL) as u8 | (held(VK_MENU) as u8) << 1 | (held(VK_SHIFT) as u8) << 2;
    for (_, vks, f) in WATCHERS.lock().unwrap().iter() {
        if vks.contains(&vk) {
            f(KeyEvent { vk, down: is_down, mods, t });
        }
    }
}

/// Stops its key watch when dropped.
pub struct KeyWatch(u64);
impl Drop for KeyWatch {
    fn drop(&mut self) {
        let mut w = WATCHERS.lock().unwrap();
        w.retain(|w| w.0 != self.0);
        set_wanted(&w);
    }
}

/// Watches key presses (key down only, no repeats) of the given virtual keys with Raw Input, without
/// consuming them, until the returned guard is dropped. Calls `on_key(vk)` on a background thread.
/// Presses are only seen while Raw Input is on (see [`raw_input_on`]).
/// One Raw Input thread serves every watch (Windows allows one keyboard registration per process).
pub fn spawn_key_watch(vks: Vec<u32>, on_key: impl Fn(u32) + Send + 'static) -> Result<KeyWatch> {
    spawn_key_events(vks, move |e| {
        if e.down {
            on_key(e.vk)
        }
    })
}

/// The same with the moment of each press and release. Mouse buttons (virtual keys 1, 2, 4, 5, 6)
/// work too; the mouse is only listened to while a watch wants one.
pub fn spawn_key_events(vks: Vec<u32>, on_key: impl Fn(KeyEvent) + Send + 'static) -> Result<KeyWatch> {
    raw_window()?;
    let id = NEXT_WATCH.fetch_add(1, SeqCst);
    let mut w = WATCHERS.lock().unwrap();
    w.push((id, vks, Box::new(on_key)));
    set_wanted(&w);
    Ok(KeyWatch(id))
}

/// Keeps Raw Input on while alive (the recorder holds one during a game, where League turns
/// registered hotkeys off). With none alive the keyboard isn't watched at all, so key presses
/// elsewhere never wake newrecord.
pub struct RawInputOn(());

pub fn raw_input_on() -> Result<RawInputOn> {
    let hwnd = raw_window()?;
    if RAW_USERS.fetch_add(1, SeqCst) == 0 {
        post_update(hwnd);
    }
    Ok(RawInputOn(()))
}

impl Drop for RawInputOn {
    fn drop(&mut self) {
        if RAW_USERS.fetch_sub(1, SeqCst) == 1 {
            if let Ok(h) = raw_window() {
                post_update(h);
            }
        }
    }
}

fn post_update(hwnd: isize) {
    unsafe {
        let _ = PostMessageW(HWND(hwnd as *mut _), WM_RAW_UPDATE, WPARAM(0), LPARAM(0));
    }
}

/// The Raw Input thread's message window (the thread starts on first use).
fn raw_window() -> Result<isize> {
    RAW_WINDOW.get_or_init(|| start_raw_thread().map_err(|e| format!("{e:#}"))).clone().map_err(|e| anyhow!(e))
}

fn start_raw_thread() -> Result<isize> {
    use windows::Win32::UI::Input::*;
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<isize>>(1);
    std::thread::Builder::new().name("nr-keys".into()).spawn(move || unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let class = windows::core::w!("newrecord.keys");
        let wc = WNDCLASSW { lpfnWndProc: Some(proc_), hInstance: inst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = match CreateWindowExW(WINDOW_EX_STYLE(0), class, class, WINDOW_STYLE(0), 0, 0, 0, 0, HWND_MESSAGE, None, inst, None) {
            Ok(h) => h,
            Err(e) => {
                let _ = tx.send(Err(anyhow!("raw input window: {e}")));
                return;
            }
        };
        let _ = tx.send(Ok(hwnd.0 as isize));
        // Presses are stamped when they get here, so get here at once (a few microseconds of work each).
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        let mut registered = [false; 2];
        // Keys held down (256-bit set), so auto-repeat counts once. No allocation per key.
        let mut down = [0u64; 4];
        let update = |registered: &mut [bool; 2], down: &mut [u64; 4]| {
            let on = RAW_USERS.load(SeqCst) > 0;
            // The keyboard (usage 6), and the mouse (usage 2) when a button is wanted.
            for (i, usage, want) in [(0, 6, on), (1, 2, on && WANTED[0].load(SeqCst) & MOUSE != 0)] {
                if want == registered[i] {
                    continue;
                }
                let dev = if want {
                    RAWINPUTDEVICE { usUsagePage: 1, usUsage: usage, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd }
                } else {
                    RAWINPUTDEVICE { usUsagePage: 1, usUsage: usage, dwFlags: RIDEV_REMOVE, hwndTarget: HWND::default() }
                };
                match RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32) {
                    Ok(()) => {
                        registered[i] = want;
                        *down = [0; 4];
                    }
                    Err(e) => warn!("raw input: {e}"),
                }
            }
        };
        update(&mut registered, &mut down);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_RAW_UPDATE {
                update(&mut registered, &mut down);
                continue;
            }
            if msg.message == WM_INPUT {
                let t = now_hns();
                let mut ri = RAWINPUT::default();
                let mut size = std::mem::size_of::<RAWINPUT>() as u32;
                let n = GetRawInputData(HRAWINPUT(msg.lParam.0 as _), RID_INPUT, Some(&mut ri as *mut _ as *mut _), &mut size, std::mem::size_of::<RAWINPUTHEADER>() as u32);
                if n != u32::MAX && n as usize >= std::mem::size_of::<RAWINPUTHEADER>() {
                    if ri.header.dwType == RIM_TYPEKEYBOARD.0 {
                        let kb = ri.data.keyboard;
                        key_event(&mut down, kb.VKey as u32, kb.Flags as u32 & RI_KEY_BREAK == 0, t);
                    } else if ri.header.dwType == RIM_TYPEMOUSE.0 {
                        // Two bits for each button: down, up.
                        let b = ri.data.mouse.Anonymous.Anonymous.usButtonFlags as u32;
                        for (i, vk) in [1, 2, 4, 5, 6].into_iter().enumerate().filter(|_| b & 0x3FF != 0) {
                            if b >> (2 * i) & 1 != 0 {
                                key_event(&mut down, vk, true, t);
                            }
                            if b >> (2 * i + 1) & 1 != 0 {
                                key_event(&mut down, vk, false, t);
                            }
                        }
                    }
                }
            }
            // WM_INPUT also needs DefWindowProc, for the system's cleanup.
            DispatchMessageW(&msg);
        }
    })?;
    rx.recv().map_err(|_| anyhow!("raw input thread ended"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registered() -> u32 {
        use windows::Win32::UI::Input::*;
        let mut n = 0u32;
        unsafe { GetRegisteredRawInputDevices(None, &mut n, std::mem::size_of::<RAWINPUTDEVICE>() as u32) };
        n
    }

    fn settle(want: u32) -> u32 {
        for _ in 0..50 {
            if registered() == want {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        registered()
    }

    /// How long a press takes from Windows to our time stamp, and that presses and releases pair up. Sends
    /// F24 (a key nothing uses) to this PC, so only on request: cargo test key_timing -- --ignored --nocapture
    #[test]
    #[ignore]
    fn key_timing() {
        let got: std::sync::Arc<Mutex<Vec<KeyEvent>>> = Default::default();
        let g = got.clone();
        let _w = spawn_key_events(vec![VK_F24.0 as u32], move |e| g.lock().unwrap().push(e)).unwrap();
        let _on = raw_input_on().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let send = |up: bool| unsafe {
            let ki = KEYBDINPUT { wVk: VK_F24, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, ..Default::default() };
            let t = now_hns();
            SendInput(&[INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }], std::mem::size_of::<INPUT>() as i32);
            t
        };
        let mut sent = Vec::new();
        for i in 0..400 {
            sent.push(send(i % 2 == 1));
            std::thread::sleep(std::time::Duration::from_millis(7));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        let got = got.lock().unwrap();
        assert_eq!(got.len(), sent.len());
        assert!(got.iter().enumerate().all(|(i, e)| e.down == (i % 2 == 0)));
        let mut late: Vec<f64> = got.iter().zip(&sent).map(|(e, s)| (e.t - s) as f64 / 1e4).collect();
        late.sort_by(f64::total_cmp);
        println!("press to time stamp, ms: median {:.3}, 99% {:.3}, worst {:.3}", late[late.len() / 2], late[late.len() * 99 / 100], late[late.len() - 1]);
        assert!(late[late.len() * 99 / 100] < 4.0);
    }

    /// The keyboard is only watched while a guard is alive; watches alone don't turn it on.
    #[test]
    fn raw_input_only_while_on() {
        let _watch = spawn_key_watch(vec![0x52], |_| {}).unwrap();
        assert_eq!(settle(0), 0);
        let a = raw_input_on().unwrap();
        let b = raw_input_on().unwrap();
        assert_eq!(settle(1), 1);
        drop(a);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(registered(), 1);
        drop(b);
        assert_eq!(settle(0), 0);
        let _c = raw_input_on().unwrap();
        assert_eq!(settle(1), 1);
        // The mouse joins only while a watch wants one of its buttons.
        let m = spawn_key_events(vec![5], |_| {}).unwrap();
        assert_eq!(settle(2), 2);
        drop(m);
        assert_eq!(settle(1), 1);
        assert_eq!(WANTED[1].load(Relaxed) & (1 << (0x52 - 64)), 1 << (0x52 - 64));
    }
}

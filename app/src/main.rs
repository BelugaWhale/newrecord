//! newrecord desktop app: records League games in the background (tray), shows the library.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use newrecord_core::library::{self, Clip, Entry, StorageConfig, GIB};
use newrecord_core::nvenc::{Codec, EncoderConfig, RateControl};
use newrecord_core::session::{self, Controls, LiveStatus, SessionConfig};
use newrecord_core::update;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, State};

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
struct Settings {
    root: String,
    quota_gb: u32,
    keep_days: u32,
    hud_key: String,
    bookmark_key: String,
    hud_seconds: u32,
    mic: bool,
    game: bool,
    desktop: bool,
    /// CBR bitrate, or the peak cap when `cq` is set.
    bitrate_mbps: u32,
    /// Old codec switch; `codec` wins when set.
    hevc: bool,
    /// "h264", "hevc" or "av1" ("" = by the `hevc` switch, else AV1 where the GPU has it, else H.264).
    codec: String,
    /// Constant quality (NVENC CQ; lower is better, AV1 1-63, H.264/HEVC 1-51); 0 = constant bitrate
    /// (AV1: CQ 35, 10-bit). AV1 and HEVC at constant quality use `EncoderConfig::compact`.
    cq: u8,
    cursor: bool,
    /// Save the ability and item keys pressed in each game, to show on its replay.
    key_presses: bool,
    /// Start (hidden, in the tray) when Windows starts, so no game is missed.
    autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            root: known_folder(&windows::Win32::UI::Shell::FOLDERID_Videos).unwrap_or_else(appdata).join("newrecord").display().to_string(),
            quota_gb: 20,
            keep_days: 3,
            hud_key: "Ctrl+F6".into(),
            bookmark_key: "Ctrl+F3".into(),
            hud_seconds: 60,
            mic: true,
            game: true,
            desktop: true,
            bitrate_mbps: 12,
            hevc: false,
            codec: String::new(),
            cq: 0,
            cursor: true,
            key_presses: true,
            autostart: true,
        }
    }
}

impl Settings {
    fn path() -> PathBuf {
        let dir = match profile() {
            Some(p) => format!("newrecord-{p}"),
            None => "newrecord".into(),
        };
        appdata().join(dir).join("settings.json")
    }

    fn load() -> Self {
        std::fs::read(Self::path()).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
    }

    fn save(&self) -> anyhow::Result<()> {
        let p = Self::path();
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(p, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    fn storage(&self) -> StorageConfig {
        StorageConfig { quota_bytes: self.quota_gb.max(1) as u64 * GIB, keep_days: self.keep_days.max(1) }
    }

    fn session(&self) -> SessionConfig {
        let mut c = SessionConfig::default();
        c.root = PathBuf::from(&self.root);
        c.storage = self.storage();
        c.cursor = self.cursor;
        c.key_presses = self.key_presses;
        c.audio.mic = self.mic;
        c.audio.game = self.game;
        c.audio.desktop = self.desktop;
        let codec = match self.codec.as_str() {
            "av1" => Codec::Av1,
            "hevc" => Codec::Hevc,
            "h264" => Codec::H264,
            _ if self.hevc => Codec::Hevc,
            // Not chosen: AV1 where the GPU has it (RTX 40, RX 7000, Intel Arc and newer), else H.264.
            _ if newrecord_core::encoder::support().codecs.contains(&"av1") => Codec::Av1,
            _ => Codec::H264,
        };
        // AV1 always runs at constant quality: 10-bit CQ 35 keeps today's quality (H.264 12 Mb/s)
        // at about half the size.
        let cq = if self.cq > 0 { self.cq } else if codec == Codec::Av1 { newrecord_core::nvenc::AV1_CQ } else { 0 };
        if cq > 0 && codec != Codec::H264 {
            c.encoder = EncoderConfig::compact(codec, cq);
        } else {
            c.encoder.codec = codec;
            if cq > 0 {
                c.encoder.rate = RateControl::ConstQuality(cq);
            }
        }
        c.encoder.bitrate_kbps = self.bitrate_mbps.clamp(2, 80) * 1000;
        c
    }
}

/// NEWRECORD_PROFILE=name runs a separate copy next to the real one, for testing: its own settings,
/// single-instance lock and WebView2 data. It never records and registers no hotkeys.
/// NEWRECORD_WV2_ARGS adds WebView2 browser arguments to it (e.g. --remote-debugging-port=N).
fn profile() -> Option<&'static str> {
    static P: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| std::env::var("NEWRECORD_PROFILE").ok().filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric())))
        .as_deref()
}

/// %APPDATA% (Roaming), asked from Windows rather than the environment.
fn appdata() -> PathBuf {
    known_folder(&windows::Win32::UI::Shell::FOLDERID_RoamingAppData)
        .unwrap_or_else(|| std::env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(".")))
}

/// A Windows known folder (Videos, AppData), wherever the user moved it.
fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        (!s.is_empty()).then(|| PathBuf::from(s))
    }
}

/// Adds or removes newrecord in the user's Run key (HKCU, no admin rights), started with --hidden.
fn set_autostart(on: bool) {
    use windows::core::w;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ};
    let Ok(exe) = std::env::current_exe() else { return };
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, w!(r"Software\Microsoft\Windows\CurrentVersion\Run"), 0, KEY_SET_VALUE | KEY_QUERY_VALUE, &mut key) != ERROR_SUCCESS {
            return;
        }
        if on {
            let v: Vec<u16> = format!("\"{}\" --hidden", exe.display()).encode_utf16().chain([0]).collect();
            let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
            let _ = RegSetValueExW(key, w!("newrecord"), 0, REG_SZ, Some(bytes));
        } else {
            let _ = RegDeleteValueW(key, w!("newrecord"));
        }
        let _ = RegCloseKey(key);
    }
}

/// The replay whose ArenaSweats overlay the player shows: its saved states and the playback time.
#[derive(Default)]
struct Replay {
    folder: PathBuf,
    t: f64,
    states: Vec<(f64, String)>,
    /// Which state the overlay page was last sent (None: send the next poll at once).
    sent: Option<(PathBuf, usize)>,
}

impl Replay {
    /// The saved state at the playback time and its index (`overlay::state_at`).
    fn now(&self) -> Option<(usize, &str)> {
        let i = self.states.partition_point(|s| s.0 <= self.t).saturating_sub(1);
        self.states.get(i).map(|s| (i, s.1.as_str()))
    }
}

/// Wakes /state polls held by the nrov protocol when the replay's overlay state changes.
static REPLAY_CHANGED: std::sync::Condvar = std::sync::Condvar::new();
/// The longest a /state poll is held. The page hides the overlay 1 s after its last answer and asks again 100 ms after
/// each one, so this leaves about half a second for a request that waits behind file reads on the UI thread.
const STATE_HOLD: Duration = Duration::from_millis(400);

struct AppState {
    replay: Mutex<Replay>,
    settings: Mutex<Settings>,
    status: Arc<Mutex<LiveStatus>>,
    controls: Arc<Controls>,
    stop: Mutex<Arc<AtomicBool>>,
    restart: AtomicBool,
    minimized: AtomicBool,
    /// The last `matches` answer and when it was made: the UI asks for `storage` right after, which reuses it.
    listed: Mutex<Option<(std::time::Instant, Vec<Entry>)>>,
    /// The tray tooltip last set.
    tip: Mutex<String>,
}

impl AppState {
    fn root(&self) -> PathBuf {
        PathBuf::from(&self.settings.lock().unwrap().root)
    }

    fn start_session(&self) {
        let stop = Arc::new(AtomicBool::new(false));
        *self.stop.lock().unwrap() = stop.clone();
        let s = self.settings.lock().unwrap().clone();
        *self.controls.hud_seconds.lock().unwrap() = s.hud_seconds.clamp(10, 120) as f64;
        let cfg = s.session();
        let _ = std::fs::create_dir_all(&cfg.root);
        let status = self.status.clone();
        let controls = self.controls.clone();
        std::thread::Builder::new()
            .name("nr-session".into())
            .spawn(move || session::run(cfg, stop, status, controls))
            .expect("session thread");
    }
}

type R<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Only folders directly inside the library root (or its Recently deleted bin) may be changed.
fn check_folder(st: &AppState, folder: &str) -> R<PathBuf> {
    let p = PathBuf::from(folder);
    let root = st.root();
    let parent = p.parent().map(Path::to_path_buf).unwrap_or_default();
    if parent == root || parent == root.join(library::DELETED_DIR) {
        Ok(p)
    } else {
        Err("not a library folder".into())
    }
}

#[tauri::command]
fn status(st: State<AppState>) -> LiveStatus {
    st.status.lock().unwrap().clone()
}

// Every command that touches the library folder is `async` (run off the window's thread): the
// folder may be on a hard drive that has gone to sleep, and spinning it up takes seconds.
#[tauri::command(async)]
fn matches(st: State<AppState>) -> Vec<Entry> {
    let list = library::list(&st.root());
    *st.listed.lock().unwrap() = Some((std::time::Instant::now(), list.clone()));
    list
}

#[derive(Serialize)]
struct Storage {
    used_bytes: u64,
    quota_bytes: u64,
    deleted: Vec<Entry>,
}

#[tauri::command(async)]
fn storage(st: State<AppState>) -> Storage {
    let cfg = st.settings.lock().unwrap().storage();
    let root = st.root();
    // The library is read once per refresh: the UI calls `matches` and then this.
    let listed = st.listed.lock().unwrap().take().filter(|l| l.0.elapsed() < Duration::from_secs(1)).map(|l| l.1);
    let list = listed.unwrap_or_else(|| library::list(&root));
    Storage { used_bytes: library::quota_usage(&list), quota_bytes: cfg.quota_bytes, deleted: library::list_deleted(&root, &cfg) }
}

#[tauri::command(async)]
fn set_favorite(st: State<AppState>, folder: String, on: bool) -> R<()> {
    library::set_favorite(&check_folder(&st, &folder)?, on).map_err(err)
}

#[tauri::command(async)]
fn delete_match(st: State<AppState>, folder: String) -> R<String> {
    let p = check_folder(&st, &folder)?;
    library::delete(&st.root(), &p, "deleted by you").map(|p| p.display().to_string()).map_err(err)
}

#[tauri::command(async)]
fn restore_match(st: State<AppState>, folder: String) -> R<String> {
    let p = check_folder(&st, &folder)?;
    library::restore(&st.root(), &p).map(|p| p.display().to_string()).map_err(err)
}

#[tauri::command(async)]
fn delete_forever(st: State<AppState>, folder: String) -> R<()> {
    let p = check_folder(&st, &folder)?;
    library::delete_forever(&st.root(), &p).map_err(err)
}

#[tauri::command]
async fn make_clip(st: State<'_, AppState>, folder: String, from: f64, to: f64, name: String, keys: Option<newrecord_core::clip::KeyArt>) -> R<Clip> {
    let p = check_folder(&st, &folder)?;
    tauri::async_runtime::spawn_blocking(move || library::make_clip(&p, from, to, &name, keys.as_ref())).await.map_err(err)?.map_err(err)
}

/// The ability and item keys pressed in a game.
#[tauri::command(async)]
fn key_presses(st: State<AppState>, folder: String) -> R<Vec<newrecord_core::keys::Saved>> {
    Ok(newrecord_core::keys::load(&check_folder(&st, &folder)?))
}

/// The player's position, so the overlay page (nrov://) answers with the state saved at that time.
#[tauri::command(async)]
fn overlay_time(st: State<AppState>, folder: String, t: f64) -> R<()> {
    let folder = check_folder(&st, &folder)?;
    let mut r = st.replay.lock().unwrap();
    if r.folder != folder {
        r.states = newrecord_core::overlay::load_states(&folder);
        r.folder = folder;
    }
    let before = r.now().map(|s| s.0);
    r.t = t;
    if r.now().map(|s| s.0) != before {
        REPLAY_CHANGED.notify_all();
    }
    Ok(())
}

/// Serves ArenaSweats Desktop's cached overlay page (from <root>\_overlay) and, at /state, the state
/// saved with the replay at the player's current time. Nothing is fetched from ArenaSweats here.
fn overlay_protocol(app: &tauri::AppHandle, req: &tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    use tauri::http::{header, Response, StatusCode};
    let st = app.state::<AppState>();
    let path = req.uri().path().trim_start_matches('/');
    let reply = |code: StatusCode, kind: &str, body: Vec<u8>| {
        Response::builder().status(code).header(header::CONTENT_TYPE, kind).header(header::CACHE_CONTROL, "no-store").body(body).unwrap()
    };
    if path == "state" {
        // ArenaSweats' page asks 10 times a second and redraws on every answer. While the state it was last sent is
        // still the one to show, the answer waits (up to STATE_HOLD) for the playback to reach another one.
        let mut r = st.replay.lock().unwrap();
        let until = std::time::Instant::now() + STATE_HOLD;
        loop {
            let key = r.now().map(|s| (r.folder.clone(), s.0));
            let now = std::time::Instant::now();
            if key.is_none() || key != r.sent || now >= until {
                r.sent = key;
                break;
            }
            r = REPLAY_CHANGED.wait_timeout(r, until - now).unwrap().0;
        }
        return match r.now() {
            Some((_, s)) => reply(StatusCode::OK, "application/json", s.as_bytes().to_vec()),
            None => reply(StatusCode::NOT_FOUND, "text/plain", b"no overlay saved".to_vec()),
        };
    }
    if path.starts_with("obs/") {
        return reply(StatusCode::OK, "application/json", b"{}".to_vec());
    }
    let path = if path.is_empty() { "overlay.html" } else { path };
    if path == "overlay.html" {
        // A fresh page: its first poll is answered at once.
        st.replay.lock().unwrap().sent = None;
    }
    if path.split('/').any(|c| c.is_empty() || c == ".." || c.contains(':') || c.contains('\\')) {
        return reply(StatusCode::BAD_REQUEST, "text/plain", Vec::new());
    }
    let file = st.root().join("_overlay").join(path);
    let kind = match file.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "png" => "image/png",
        "ttf" => "font/ttf",
        "woff2" => "font/woff2",
        "json" => "application/json",
        _ => "application/octet-stream",
    };
    match std::fs::read(&file) {
        Ok(b) => reply(StatusCode::OK, kind, b),
        Err(_) => reply(StatusCode::NOT_FOUND, "text/plain", Vec::new()),
    }
}

#[tauri::command]
fn bookmark(st: State<AppState>) {
    st.controls.bookmark.store(true, SeqCst);
}

#[tauri::command]
fn toggle_hud(st: State<AppState>) {
    st.controls.toggle_hud.store(true, SeqCst);
}

#[tauri::command(async)]
fn show_in_folder(path: String) -> R<()> {
    let p = PathBuf::from(&path);
    let mut c = std::process::Command::new("explorer");
    if p.is_file() {
        c.arg(format!("/select,{}", p.display()));
    } else {
        c.arg(&p);
    }
    c.spawn().map(|_| ()).map_err(err)
}

/// The release to update to, if there is one, and when GitHub was asked.
static UPDATE: Mutex<Option<(std::time::Instant, Option<update::Release>)>> = Mutex::new(None);

/// The version to update to, if there is one. Asked when the window opens, at most every 6 hours.
#[tauri::command]
async fn update_check() -> Option<String> {
    tauri::async_runtime::spawn_blocking(|| {
        let mut last = UPDATE.lock().unwrap();
        if let Some((_, r)) = last.as_ref().filter(|(t, _)| t.elapsed() < Duration::from_secs(6 * 3600)) {
            return r.as_ref().map(|r| r.version.clone());
        }
        // A test copy can pretend to be an older version.
        let mine = profile().and_then(|_| std::env::var("NEWRECORD_AS_VERSION").ok()).unwrap_or_else(|| env!("CARGO_PKG_VERSION").into());
        match update::newer_than(&mine) {
            Ok(r) => {
                let v = r.as_ref().map(|r| r.version.clone());
                *last = Some((std::time::Instant::now(), r));
                v
            }
            Err(e) => {
                log::info!("update check: {e:#}");
                None
            }
        }
    })
    .await
    .unwrap_or(None)
}

/// Updates in one go: downloads the installer, closes newrecord and installs; the installer opens the
/// new version. Not while a game is on.
#[tauri::command]
async fn update_app(app: tauri::AppHandle) -> R<()> {
    let busy = || app.state::<AppState>().status.lock().unwrap().state != "idle";
    const LATER: &str = "A game is on. Update when it's over.";
    if busy() {
        return Err(LATER.into());
    }
    let r = UPDATE.lock().unwrap().as_ref().and_then(|(_, r)| r.clone()).ok_or("There is no update.")?;
    let version = r.version.clone();
    let file = tauri::async_runtime::spawn_blocking(move || update::download(&r)).await.map_err(|e| e.to_string())?.map_err(|e| {
        log::warn!("update: {e:#}");
        format!("{e:#}")
    })?;
    if busy() {
        return Err(LATER.into());
    }
    log::info!("updating to {version}: {} {}", file.display(), update::INSTALL.join(" "));
    if profile().is_some() {
        return Ok(()); // a test copy installs nothing
    }
    std::process::Command::new(&file).args(update::INSTALL).spawn().map_err(|e| format!("could not start the installer: {e}"))?;
    app.exit(0);
    Ok(())
}

/// The latest installer in the user's browser, for when updating here fails.
#[tauri::command]
fn open_update() -> R<()> {
    if profile().is_some() {
        return Ok(()); // a test copy opens nothing on the user's screen
    }
    use windows::core::{w, HSTRING};
    use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let r = unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(update::DOWNLOAD), None, None, SW_SHOWNORMAL) };
    // Above 32 means it opened.
    if r.0 as usize > 32 { Ok(()) } else { Err(format!("could not open the browser ({})", r.0 as usize)) }
}

#[derive(Serialize)]
struct AppInfo {
    version: &'static str,
    /// The GPU and the formats it can record.
    #[serde(flatten)]
    support: newrecord_core::encoder::Support,
}

/// Version and what this PC can record (the GPU check runs once, off the UI thread).
#[tauri::command]
async fn app_info() -> AppInfo {
    let support = tauri::async_runtime::spawn_blocking(newrecord_core::encoder::support).await.unwrap_or_default();
    AppInfo { version: env!("CARGO_PKG_VERSION"), support }
}

#[tauri::command]
fn get_settings(st: State<AppState>) -> Settings {
    st.settings.lock().unwrap().clone()
}

/// Saves settings. Recording settings apply from the next game (the recorder restarts when idle);
/// hotkeys apply after the app restarts.
#[tauri::command]
fn save_settings(app: tauri::AppHandle, st: State<AppState>, settings: Settings) -> R<()> {
    settings.save().map_err(err)?;
    if profile().is_none() {
        set_autostart(settings.autostart);
    }
    *st.settings.lock().unwrap() = settings;
    if !st.restart.swap(true, SeqCst) && profile().is_none() {
        // Restart the recorder with the new settings once it is idle (a game being recorded is finished first).
        std::thread::spawn(move || {
            let st = app.state::<AppState>();
            while !matches!(st.status.lock().unwrap().state.as_str(), "idle" | "") {
                std::thread::sleep(Duration::from_secs(2));
            }
            st.restart.store(false, SeqCst);
            st.stop.lock().unwrap().store(true, SeqCst);
            std::thread::sleep(Duration::from_secs(3));
            st.start_session();
        });
    }
    Ok(())
}

/// The tray tooltip: what the recorder is doing.
fn tray_tip(s: &LiveStatus) -> String {
    let t = s.elapsed.max(0.0) as u64;
    match s.state.as_str() {
        "recording" => format!("newrecord: recording {} {}:{:02}", s.mode, t / 60, t % 60),
        "saving" => "newrecord: saving the game".to_string(),
        "waiting" => "newrecord: League is open, waiting for the match".to_string(),
        _ => "newrecord: waiting for League".to_string(),
    }
}

/// Shows the window, creating it if it was closed. Closing it frees the whole WebView (about
/// 100 MB); recording carries on in the tray either way.
fn show_main(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return;
    }
    if let Some(cfg) = app.config().app.windows.first() {
        let mut cfg = cfg.clone();
        if let Some(p) = profile() {
            cfg.title = format!("newrecord ({p})");
            // Tests run while admin works: created hidden, then shown off screen without taking focus
            // (Tauri would put an off-screen position back on a monitor), and kept out of the taskbar.
            if std::env::var("NEWRECORD_OFFSCREEN").is_ok() {
                (cfg.visible, cfg.focus, cfg.skip_taskbar) = (false, false, true);
            }
            if let Ok(extra) = std::env::var("NEWRECORD_WV2_ARGS") {
                cfg.additional_browser_args = Some(format!("{} {extra}", cfg.additional_browser_args.unwrap_or_default()));
            }
        }
        let built = tauri::WebviewWindowBuilder::from_config(app, &cfg).map(|b| match profile() {
            Some(_) => b.data_directory(Settings::path().with_file_name("webview")),
            None => b,
        });
        match built.and_then(|b| b.build()) {
            Ok(w) => {
                if cfg.focus {
                    let _ = w.set_focus();
                }
                if !cfg.visible {
                    if let Ok(h) = w.hwnd() {
                        use windows::Win32::Foundation::HWND;
                        use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNOACTIVATE};
                        let h = HWND(h.0);
                        unsafe {
                            let _ = SetWindowPos(h, None, -20000, 0, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                        }
                    }
                }
            }
            Err(e) => log::warn!("window: {e}"),
        }
    }
}

/// A minimised window's WebView is set invisible: the page counts as hidden (no drawing, timers slowed, the UI
/// stops polling) and WebView2 is asked to keep its memory low. Shown again, it is set back.
fn set_webview_shown(w: &tauri::WebviewWindow, shown: bool) {
    let _ = w.with_webview(move |wv| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        };
        use windows_core_wv2::Interface;
        let c = wv.controller();
        let _ = c.SetIsVisible(shown);
        if let Ok(w19) = c.CoreWebView2().and_then(|v| v.cast::<ICoreWebView2_19>()) {
            let level = if shown { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL } else { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW };
            let _ = w19.SetMemoryUsageTargetLevel(level);
        }
    });
}

/// One copy of newrecord at a time (two would record the same game twice). A second start (the Start
/// menu icon while newrecord sits in the tray) asks the first to open its window, unless it is the
/// `--hidden` start with Windows.
fn single_instance() -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::{CreateMutexW, OpenEventW, SetEvent, EVENT_MODIFY_STATE};
    let name = HSTRING::from(format!("Local\\newrecord.single-instance{}", profile_suffix()));
    unsafe {
        let h = CreateMutexW(None, true, &name);
        // Keep the handle for the life of the process.
        std::mem::forget(h);
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return true;
        }
        if !std::env::args().any(|a| a == "--hidden") {
            if let Ok(e) = OpenEventW(EVENT_MODIFY_STATE, false, &show_event_name()) {
                let _ = SetEvent(e);
            }
        }
        false
    }
}

fn profile_suffix() -> String {
    profile().map(|p| format!(".{p}")).unwrap_or_default()
}

fn show_event_name() -> windows::core::HSTRING {
    windows::core::HSTRING::from(format!("Local\\newrecord.show{}", profile_suffix()))
}

/// Opens the window whenever a second start of newrecord asks for it.
fn listen_for_show(app: tauri::AppHandle) {
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    let Ok(e) = (unsafe { CreateEventW(None, false, false, &show_event_name()) }) else { return };
    let e = e.0 as usize;
    std::thread::spawn(move || loop {
        let h = windows::Win32::Foundation::HANDLE(e as _);
        if unsafe { WaitForSingleObject(h, INFINITE) }.0 != 0 {
            return;
        }
        let a = app.clone();
        let _ = app.run_on_main_thread(move || show_main(&a));
    });
}

/// newrecord.log, opened at the first line and kept open.
struct Logger(Mutex<Option<std::fs::File>>);
static LOGGER: Logger = Logger(Mutex::new(None));
impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            use std::io::Write;
            let mut f = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if f.is_none() {
                *f = std::fs::OpenOptions::new().create(true).append(true).open(Settings::path().with_file_name("newrecord.log")).ok();
            }
            if let Some(f) = f.as_mut() {
                let _ = writeln!(f, "[{}] {}", r.level(), r.args());
            }
        }
    }
    fn flush(&self) {}
}

fn main() {
    if !single_instance() {
        return;
    }
    let first_run = !Settings::path().exists();
    let settings = Settings::load();
    let _ = std::fs::create_dir_all(Settings::path().parent().unwrap());
    if first_run {
        // Keep the first defaults (library folder, Start with Windows) even if later versions change them.
        let _ = settings.save();
    }
    log::set_logger(&LOGGER).ok();
    log::set_max_level(log::LevelFilter::Info);
    log::info!("newrecord started; settings in {}", Settings::path().display());
    let start_hidden = std::env::args().any(|a| a == "--hidden");
    let state = AppState {
        replay: Mutex::new(Replay::default()),
        settings: Mutex::new(settings.clone()),
        status: Arc::new(Mutex::new(LiveStatus::default())),
        controls: Arc::new(Controls::new()),
        stop: Mutex::new(Arc::new(AtomicBool::new(false))),
        restart: AtomicBool::new(false),
        minimized: AtomicBool::new(false),
        listed: Mutex::new(None),
        tip: Mutex::new(String::new()),
    };
    // Tauri's default async runtime starts a worker per CPU thread (16 here) for a few IPC calls and make_clip
    // (which blocks on spawn_blocking's own threads anyway). Two workers are plenty.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("async runtime");
    tauri::async_runtime::set(runtime.handle().clone());

    tauri::Builder::default()
        .manage(state)
        .on_window_event(|window, e| {
            if let tauri::WindowEvent::Resized(_) = e {
                let min = window.is_minimized().unwrap_or(false);
                let st = window.state::<AppState>();
                if st.minimized.swap(min, SeqCst) != min {
                    if let Some(w) = window.app_handle().get_webview_window(window.label()) {
                        set_webview_shown(&w, !min);
                    }
                }
            }
        })
        .register_asynchronous_uri_scheme_protocol("nrov", |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            std::thread::spawn(move || responder.respond(overlay_protocol(&app, &req)));
        })
        .invoke_handler(tauri::generate_handler![
            status,
            matches,
            storage,
            set_favorite,
            delete_match,
            restore_match,
            delete_forever,
            make_clip,
            bookmark,
            toggle_hud,
            overlay_time,
            key_presses,
            show_in_folder,
            get_settings,
            save_settings,
            app_info,
            update_check,
            update_app,
            open_update
        ])
        .setup(move |app| {
            listen_for_show(app.handle().clone());
            let st = app.state::<AppState>();
            if profile().is_some() {
                // What the recorder reports when no game is on.
                st.status.lock().unwrap().state = "idle".into();
            }
            if profile().is_none() {
                set_autostart(settings.autostart);
                // Arena games saved while the League client was closed get their match data when it opens
                // again (lcu::catch_up): once as it opens, then every 10 minutes while it runs.
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    let mut tried = std::collections::HashSet::new();
                    let mut last: Option<std::time::Instant> = None;
                    loop {
                        std::thread::sleep(Duration::from_secs(60));
                        if newrecord_core::lcu::client().is_err() {
                            (tried, last) = (Default::default(), None);
                        } else if last.map_or(true, |t| t.elapsed() > Duration::from_secs(600)) {
                            last = Some(std::time::Instant::now());
                            newrecord_core::lcu::catch_up(&h.state::<AppState>().root(), &mut tried);
                        }
                    }
                });
                std::thread::spawn(|| {
                    let s = newrecord_core::encoder::support();
                    match &s.error {
                        None => log::info!("GPU: {}; can record {}{}", s.gpu, s.codecs.join(", "), if s.through_windows { " through Windows" } else { "" }),
                        Some(e) => log::warn!("can't record on this PC ({}): {e}", if s.gpu.is_empty() { "no GPU" } else { &s.gpu }),
                    }
                });
                st.start_session();
                newrecord_core::session::spawn_perf_log(st.root(), st.status.clone());
                // Hotkeys work while the game has focus (RegisterHotKey; no hooks).
                let controls = st.controls.clone();
                let _ = newrecord_core::hotkeys::spawn(vec![settings.hud_key.clone(), settings.bookmark_key.clone()], move |id| match id {
                    0 => controls.toggle_hud.store(true, SeqCst),
                    _ => controls.bookmark.store(true, SeqCst),
                });
            }

            let open = MenuItem::with_id(app, "open", "Open newrecord", true, None::<&str>)?;
            let hud = MenuItem::with_id(app, "hud", "Replay last minute", true, None::<&str>)?;
            let folder = MenuItem::with_id(app, "folder", "Open recordings folder", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let menu = Menu::with_items(app, &[&open, &hud, &folder, &sep, &quit])?;
            TrayIconBuilder::with_id("tray")
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("newrecord")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, e| match e.id.as_ref() {
                    "open" => show_main(app),
                    "hud" => app.state::<AppState>().controls.toggle_hud.store(true, SeqCst),
                    "folder" => {
                        let _ = show_in_folder(app.state::<AppState>().root().display().to_string());
                    }
                    "quit" => {
                        let st = app.state::<AppState>();
                        st.stop.lock().unwrap().store(true, SeqCst);
                        // A game being recorded is finished and saved before exit.
                        for _ in 0..100 {
                            if !matches!(st.status.lock().unwrap().state.as_str(), "recording" | "saving") {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(200));
                        }
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, e| match e {
                    TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => show_main(tray.app_handle()),
                    // The tooltip is brought up to date when the pointer is over the icon, the only time it shows.
                    TrayIconEvent::Enter { .. } | TrayIconEvent::Move { .. } => {
                        let st = tray.app_handle().state::<AppState>();
                        let tip = tray_tip(&st.status.lock().unwrap());
                        let mut last = st.tip.lock().unwrap();
                        if *last != tip {
                            let _ = tray.set_tooltip(Some(&tip));
                            *last = tip;
                        }
                    }
                    _ => {}
                })
                .build(app)?;
            if !start_hidden {
                show_main(app.handle());
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("newrecord failed to start")
        .run(|_app, e| {
            // Closing the window keeps recording in the tray; only Quit exits.
            if let tauri::RunEvent::ExitRequested { api, code: None, .. } = e {
                api.prevent_exit();
            }
        });
}

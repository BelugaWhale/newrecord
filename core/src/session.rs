//! Automatic recording: waits for a League game, records it, follows its events, and saves
//! `match.mp4` + `match.json` in a folder per game.

use crate::events::{Event, Kind, Round, Tracker};
use crate::league::{self, WindowInfo};
use crate::live::{GameClock, LocalApi};
use crate::nvenc::EncoderConfig;
use crate::recorder::{AudioConfig, RecordConfig, Recording};
use crate::util::now_hns;
use anyhow::Result;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub root: PathBuf,
    pub encoder: EncoderConfig,
    pub audio: AudioConfig,
    pub cursor: bool,
    pub storage: crate::library::StorageConfig,
    /// Save ArenaSweats Desktop's stream-overlay state with each game (when Desktop is running).
    pub arenasweats_overlay: bool,
    /// Save the ability and item key presses with each game (crate::keys).
    pub key_presses: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self { root: PathBuf::from(r"E:\videos\League"), encoder: EncoderConfig::default(), audio: AudioConfig::default(), cursor: true, storage: Default::default(), arenasweats_overlay: true, key_presses: true }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct MatchInfo {
    pub version: u32,
    /// Local start time, "YYYY-MM-DD HH:MM:SS".
    pub started: String,
    pub mode: String,
    pub game_mode: String,
    pub champion: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partner: Option<String>,
    /// Arena teammates (teams of 3), from shared kills and assists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub teammates: Vec<String>,
    pub riot_id: String,
    /// Riot's game id (from the League client), to fetch the match timeline after the game.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_id: Option<u64>,
    pub duration: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    pub kda: [u32; 3],
    pub video: String,
    pub tracks: Vec<String>,
    pub events: Vec<Event>,
    pub rounds: Vec<Round>,
    #[serde(default)]
    pub favorite: bool,
    pub size_bytes: u64,
    /// Each ultimate-key press and whether it cast the ultimate (for checking the detector).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ult_checks: Vec<UltCheck>,
    /// Every fresh R cooldown seen on the icon (video seconds), with or without a press.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ult_cooldowns: Vec<f64>,
    /// Each summoner spell key press and whether it cast Flash (for checking the detector).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spell_checks: Vec<crate::flash::SpellCheck>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct UltCheck {
    /// Video seconds of the press.
    pub t: f64,
    /// R icon blue share before/after the press (version 0.1.1's rule; no longer filled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<f32>,
    pub ult: bool,
    /// Seconds from this press to the cooldown start it was matched with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_after: Option<f64>,
    /// Cast in the Arena shop between rounds (no marker).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shop: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LiveStatus {
    /// "idle", "waiting" (game window open, match not started), "recording", "saving".
    pub state: String,
    pub mode: String,
    pub champion: String,
    /// Arena teammates seen so far (from shared kills and assists).
    pub teammates: Vec<String>,
    pub elapsed: f64,
    pub kda: [u32; 3],
    pub rounds: u32,
    pub folder: String,
    pub last_saved: Option<String>,
    pub error: Option<String>,
    pub peaks: [f32; 4],
    pub bytes: u64,
    /// Video frames repeated (no new game frame in time) and encoded late, so far.
    pub repeated: u64,
    pub late: u64,
}

pub fn mode_name(game_mode: &str) -> String {
    match game_mode.to_ascii_uppercase().as_str() {
        "CHERRY" => "Arena".into(),
        "ARAM" => "ARAM".into(),
        "CLASSIC" => "Summoner's Rift".into(),
        "URF" | "ARURF" => "URF".into(),
        "" => "League".into(),
        other => {
            let mut s = other.to_lowercase();
            if let Some(c) = s.get_mut(0..1) {
                c.make_ascii_uppercase();
            }
            s
        }
    }
}

fn local_time() -> (String, String) {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond),
        format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond),
    )
}

fn safe_name(s: &str) -> String {
    s.chars().filter(|c| !r#"<>:"/\|?*"#.contains(*c) && !c.is_control()).collect::<String>().trim().to_string()
}

/// A request from the UI, the tray or a hotkey (HUD toggle, bookmark). Setting it wakes the
/// recording loop at once, so the loop can sleep between its polls instead of checking every 50 ms.
#[derive(Default)]
pub struct Request(AtomicBool);

/// Set when a request arrives; the recording loop waits on it.
static WAKE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

impl Request {
    pub fn store(&self, on: bool, order: Ordering) {
        self.0.store(on, order);
        if on {
            *WAKE.0.lock().unwrap() = true;
            WAKE.1.notify_all();
        }
    }

    pub fn load(&self, order: Ordering) -> bool {
        self.0.load(order)
    }

    pub fn swap(&self, on: bool, order: Ordering) -> bool {
        self.0.swap(on, order)
    }
}

/// Sleeps for `d`, or less when a request arrives.
fn wait_request(d: Duration) {
    let g = WAKE.0.lock().unwrap();
    let (mut g, _) = WAKE.1.wait_timeout_while(g, d, |woken| !*woken).unwrap();
    *g = false;
}

/// Requests from the UI and hotkeys, handled by the recording thread.
#[derive(Default)]
pub struct Controls {
    pub bookmark: Request,
    pub toggle_hud: Request,
    /// QPC times (100 ns) of ultimate-key presses while the game had focus.
    pub ult_presses: Mutex<Vec<i64>>,
    /// Summoner spell key presses while the game had focus: (0 = D, 1 = F; QPC time).
    pub spell_presses: Mutex<Vec<(usize, i64)>>,
    /// Seconds the replay HUD shows.
    pub hud_seconds: Mutex<f64>,
}

impl Controls {
    pub fn new() -> Self {
        Self { hud_seconds: Mutex::new(60.0), ..Default::default() }
    }
}

/// Ultimate markers (crate::ult), except for casts in the Arena shop between rounds. Every R press and
/// its verdict is saved in `ult_checks` either way, to check against the video (`nrec ult-replay`).
const SHOW_ULTS: bool = true;

/// How often the idle recorder looks for the game window. The window opens with the loading
/// screen, well before the match (and the recording) starts, so a slow look loses nothing.
const IDLE_POLL: Duration = Duration::from_secs(3);
/// The recording loop's beat: live meters for the UI. Hotkeys don't wait for it (they wake the loop).
const TICK: Duration = Duration::from_millis(250);

/// Runs until `stop` is set: records every League game that starts.
pub fn run(cfg: SessionConfig, stop: Arc<AtomicBool>, status: Arc<Mutex<LiveStatus>>, controls: Arc<Controls>) {
    set(&status, |s| s.state = "idle".into());
    while !stop.load(SeqCst) {
        if let Some(w) = league::find_game_window() {
            let game = w.hwnd;
            if let Err(e) = record_game(&cfg, w, &stop, &status, &controls) {
                warn!("game recording failed: {e:#}");
                set(&status, |s| s.error = Some(format!("{e:#}")));
            }
            set(&status, |s| s.state = "idle".into());
            // Wait for this game's window to go away before looking for the next game (a new game
            // has a new window, so it is picked up at once).
            while !stop.load(SeqCst) && league::find_game_window().is_some_and(|x| x.hwnd == game) {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        std::thread::sleep(IDLE_POLL);
    }
}

fn set(status: &Mutex<LiveStatus>, f: impl FnOnce(&mut LiveStatus)) {
    if let Ok(mut s) = status.lock() {
        f(&mut s);
    }
}

fn record_game(cfg: &SessionConfig, window: WindowInfo, stop: &AtomicBool, status: &Mutex<LiveStatus>, controls: &Arc<Controls>) -> Result<()> {
    set(status, |s| {
        s.state = "waiting".into();
        s.error = None;
    });
    let api = LocalApi::new()?;
    let mut clock = GameClock::default();
    // Wait for the match to start (the API answers once loading is over).
    let mode = loop {
        if stop.load(SeqCst) || league::find_game_window().is_none() {
            return Ok(());
        }
        if let Ok((gt, mid, rtt, mode)) = api.game_clock() {
            if gt > 0.0 {
                clock.update(gt, mid, rtt);
                break mode;
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let (started, folder_stamp) = local_time();
    let folder = cfg.root.join(&folder_stamp);
    let out = folder.join("match.mp4");
    let mut tracker = Tracker::default();
    tracker.mode = mode.clone();
    info!("game started ({mode}), recording to {}", out.display());
    // Keys are watched only during the game: Raw Input for the hotkeys while League has focus (it
    // turns registered hotkeys off), and League's ability and item keys while the game has focus.
    let _raw_input = crate::hotkeys::raw_input_on().map_err(|e| warn!("raw input: {e:#}")).ok();
    let hud_fits = crate::ult::taps_placed_for_this_hud();
    let mut keys = crate::keys::KeyLog::new(&folder, hud_fits);
    let watch_keys = |keys: &crate::keys::KeyLog| {
        let (c, game, b, log) = (controls.clone(), window.hwnd, keys.bindings.clone(), cfg.key_presses.then(|| keys.events()));
        let vks = b.read().unwrap().keys();
        crate::hotkeys::spawn_key_events(vks, move |e| {
            if e.down {
                if unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as isize != game {
                    return;
                }
                match b.read().unwrap().slot(e.vk, e.mods) {
                    Some(crate::keys::R) => c.ult_presses.lock().unwrap().push(e.t),
                    Some(s @ (crate::keys::D | crate::keys::F)) => c.spell_presses.lock().unwrap().push((s - crate::keys::D, e.t)),
                    _ => {}
                }
            }
            if let Some(l) = &log {
                l.lock().unwrap().push(e);
            }
        })
        .map_err(|e| warn!("key watch: {e:#}"))
        .ok()
    };
    let mut key_watch = watch_keys(&keys);
    let rec = Recording::start(RecordConfig { out: out.clone(), window: window.clone(), encoder: crate::encoder::usable(cfg.encoder.clone()), cursor: cfg.cursor, audio: cfg.audio.clone() })?;
    rec.stats.watch_icons.store(hud_fits && cfg.key_presses, SeqCst);
    // The League client knows the game's id while it runs; ask it in the background.
    let game_id: Arc<Mutex<Option<u64>>> = Arc::default();
    if mode == "CHERRY" {
        let slot = game_id.clone();
        let _ = std::thread::Builder::new().name("nr-gameid".into()).spawn(move || {
            for _ in 0..18 {
                if let Some(id) = crate::lcu::current_game_id() {
                    info!("game id {id}");
                    *slot.lock().unwrap() = Some(id);
                    return;
                }
                std::thread::sleep(Duration::from_secs(10));
            }
            warn!("game id: League client did not answer");
        });
    }
    // Presses from before the game (nothing to replay or mark yet) don't carry into it.
    controls.toggle_hud.store(false, SeqCst);
    controls.bookmark.store(false, SeqCst);
    set(status, |s| {
        s.state = "recording".into();
        s.mode = mode_name(&mode);
        s.folder = folder.display().to_string();
        s.champion.clear();
        s.kda = [0; 3];
        s.teammates.clear();
        s.rounds = 0;
    });

    let mut game_end_at: Option<Instant> = None;
    let mut phase = crate::tap::PhaseTracker::default();
    let mut phases: Vec<(f64, crate::tap::Phase)> = Vec::new();
    // Ultimates: R presses (QPC), fresh R cooldowns found on the icon, and the casts matched to them.
    let ult_taps = hud_fits;
    let mut cooldowns = crate::ult::CooldownTracker::default();
    let mut ready = crate::ult::ReadyRuns::default();
    let mut matcher = crate::ult::CastMatcher::default();
    let mut presses: Vec<i64> = Vec::new();
    let mut cooldown_starts: Vec<i64> = Vec::new();
    let mut casts: Vec<(i64, i64, bool)> = Vec::new();
    // Close calls: the player's health from the Live Client Data API (crate::closecall).
    let mut close = crate::closecall::CloseCalls::default();
    let mut last_gt = 0.0f64;
    let mut ult_name = String::new();
    let mut flash = crate::flash::FlashWatch::default();
    controls.ult_presses.lock().unwrap().clear();
    controls.spell_presses.lock().unwrap().clear();
    let mut hud: Option<crate::hud::Hud> = None;
    let overlay_stop = Arc::new(AtomicBool::new(false));
    if cfg.arenasweats_overlay {
        let (f, cache, stats, s) = (folder.clone(), cfg.root.join("_overlay"), rec.stats.clone(), overlay_stop.clone());
        let _ = std::thread::Builder::new().name("nr-overlay".into()).spawn(move || crate::overlay::record(f, cache, stats, s));
    }
    let mut identified = false;
    // Each 250 ms tick refreshes the live meters; the API is asked less often: events every 1 s,
    // the game clock every 2 s, players every 5 s until we know who we are. Event times come from
    // the game (EventTime), so polling slower costs no accuracy, and the game serves fewer requests.
    let mut tick: u64 = 0;
    let mut next = Instant::now();
    while rec.is_running() && !stop.load(SeqCst) {
        wait_request(next.saturating_duration_since(Instant::now()));
        if controls.toggle_hud.swap(false, SeqCst) {
            match hud.take() {
                Some(h) if h.is_open() => {
                    h.close();
                    info!("replay HUD closed");
                }
                _ => {
                    let secs = *controls.hud_seconds.lock().unwrap();
                    match open_hud(&rec, &window, &tracker, secs) {
                        Ok(h) => {
                            info!("replay HUD opened (last {secs:.0} s)");
                            hud = Some(h);
                        }
                        Err(e) => warn!("replay HUD: {e:#}"),
                    }
                }
            }
        }
        let start_hns = rec.stats.start_hns.load(SeqCst);
        if controls.bookmark.swap(false, SeqCst) && start_hns != 0 {
            let t = (now_hns() - start_hns) as f64 / 1e7;
            tracker.add_event(Kind::Bookmark, t, "Bookmark");
            info!("bookmark at {t:.1} s");
        }
        let now = Instant::now();
        if now < next {
            continue; // woken early by a request
        }
        next = (next + TICK).max(now);
        tick += 1;
        // The game is over when its window is gone: leaving after being knocked out (Arena) or a
        // crash sends no GameEnd event, and the capture would otherwise keep repeating the last frame.
        if tick % 4 == 1 && !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(window.hwnd()) }.as_bool() {
            info!("game window closed");
            break;
        }
        if tick % 8 == 2 {
            if let Ok((gt, mid, rtt, _)) = api.game_clock() {
                // A game clock far behind ours means the API is serving a new game: this one ended.
                if last_gt > 60.0 && gt + 30.0 < last_gt {
                    info!("game clock went back from {last_gt:.0} s to {gt:.0} s: a new game");
                    break;
                }
                last_gt = last_gt.max(gt);
                clock.update(gt, mid, rtt);
            }
        }
        if !identified && tick % 20 == 1 {
            if let (Ok(name), Ok(players)) = (api.get("activeplayername"), api.get("playerlist")) {
                tracker.set_players(name.as_str().unwrap_or(""), &players);
                if let Some(me) = tracker.me().and_then(|i| players.get(i)) {
                    flash.set_player(me);
                }
                identified = !tracker.champion.is_empty();
                let champ = tracker.champion.clone();
                set(status, |s| s.champion = champ);
            }
        }
        let second = tick % 4 == 0;
        if tick % 20 == 3 && keys.reload() {
            drop(key_watch.take());
            key_watch = watch_keys(&keys);
        }
        if start_hns != 0 && second && cfg.key_presses {
            keys.step(now_hns(), start_hns, &rec.stats.jumps, false);
        }
        if start_hns != 0 && identified && second {
            if let Ok(ev) = api.get(&format!("eventdata?eventID={}", tracker.next_event_id)) {
                let c = clock;
                let seen = tracker.events.len();
                tracker.ingest(&ev, |gt| (c.to_hns(gt) - start_hns) as f64 / 1e7);
                for e in &tracker.events[seen..] {
                    match e.kind {
                        Kind::Kill => close.kill(e.t),
                        Kind::Death => close.death(e.t),
                        _ => {}
                    }
                }
                if tracker.result.is_some() && game_end_at.is_none() {
                    game_end_at = Some(Instant::now());
                }
            }
        }
        if start_hns != 0 && identified && tick % 2 == 0 {
            let t = (now_hns() - start_hns) as f64 / 1e7;
            if let Ok(p) = api.get("activeplayer") {
                let s = &p["championStats"];
                if let (Some(cur), Some(max)) = (s["currentHealth"].as_f64(), s["maxHealth"].as_f64()) {
                    close.health(t, cur, max);
                }
            }
            if second {
                for m in close.poll(t) {
                    info!("{} at {:.1} s", m.label(), m.t);
                    tracker.add_event(Kind::CloseCall, m.t, &m.label());
                }
            }
        }
        // Arena phases from the icon above the round timer (shop = yellow, fight = grey swords).
        if start_hns != 0 && second {
            let fresh = rec.stats.taps[1].since(phase.last_t());
            for (t, p) in phase.feed(&fresh) {
                let v = (t - start_hns) as f64 / 1e7;
                info!("arena phase {:?} at {:.1} s", p, v);
                phases.push((v, p));
                // Between Arena rounds the encoder may spend fewer bits (EncoderConfig::calm_quality).
                rec.stats.calm.store(p == crate::tap::Phase::Shop && tracker.is_arena(), SeqCst);
                if p == crate::tap::Phase::Fight && tracker.is_arena() {
                    let n = phases.iter().filter(|x| x.1 == crate::tap::Phase::Fight).count() as u32;
                    set(status, |s| s.rounds = n);
                }
            }
        }
        // Ultimates: a fresh cooldown on the R icon, given to the R press that cast it (crate::ult).
        if start_hns != 0 && second && ult_taps {
            presses.extend(controls.ult_presses.lock().unwrap().drain(..));
            // The taps come every 2nd frame, about 30 a second; far fewer can hide a cast's fill.
            if tick % 40 == 0 {
                let n = rec.stats.taps[0].since(now_hns() - 100_000_000).len();
                if n < 150 {
                    info!("R icon taps: {n} in the last 10 s");
                }
            }
            ready.feed(&rec.stats.taps[2].since(ready.last_t()));
            let fresh = rec.stats.taps[0].since(cooldowns.last_t());
            for start in cooldowns.feed(&fresh) {
                cooldown_starts.push(start);
                let v = (start - start_hns) as f64 / 1e7;
                let p = match matcher.cast(&presses, start, &ready) {
                    crate::ult::Cast::Press(p) => p,
                    other => {
                        info!("R cooldown from {v:.1} s: {other:?}");
                        continue;
                    }
                };
                let t = (p - start_hns) as f64 / 1e7;
                // Arena: casts while shopping between rounds (cooldowns reset when the round starts).
                let shop = tracker.is_arena() && phases.iter().rev().find(|x| x.0 <= t).is_some_and(|x| x.1 == crate::tap::Phase::Shop);
                casts.push((p, start, shop));
                info!("ultimate at {t:.1} s (cooldown from {v:.1} s){}", if shop { " in the shop" } else { "" });
                if SHOW_ULTS && !shop {
                    if ult_name.is_empty() {
                        ult_name = api.get("activeplayerabilities").ok().and_then(|v| v["R"]["displayName"].as_str().map(String::from)).unwrap_or_else(|| "Ultimate".into());
                    }
                    tracker.add_event(Kind::Ultimate, t, &ult_name);
                }
            }
            // Flash: the same on its summoner spell icon (crate::flash); not in the Arena shop either.
            let spells: Vec<(usize, i64)> = controls.spell_presses.lock().unwrap().drain(..).collect();
            for (p, _) in flash.step(spells, &rec.stats.taps[3..5]) {
                let t = (p - start_hns) as f64 / 1e7;
                let shop = tracker.is_arena() && phases.iter().rev().find(|x| x.0 <= t).is_some_and(|x| x.1 == crate::tap::Phase::Shop);
                info!("{} at {t:.1} s{}", flash.label(), if shop { " in the shop" } else { "" });
                if !shop {
                    tracker.add_event(Kind::Flash, t, flash.label());
                }
            }
        }
        let (elapsed, peaks, bytes) = (rec.elapsed(), [0, 1, 2, 3].map(|i| rec.stats.peak(i)), rec.stats.bytes.load(Relaxed));
        let (repeated, late) = (rec.stats.repeated_frames.load(Relaxed), rec.stats.late_frames.load(Relaxed));
        let score = second.then(|| (tracker.kda(), if tracker.is_arena() { tracker.teammates() } else { Vec::new() }));
        set(status, |s| {
            s.elapsed = elapsed;
            s.repeated = repeated;
            s.late = late;
            s.peaks = peaks;
            s.bytes = bytes;
            if let Some((kda, mates)) = score {
                s.kda = [kda.0, kda.1, kda.2];
                s.teammates = mates;
            }
        });
        // Keep 5 s of the victory/defeat screen, then stop.
        if game_end_at.map(|t| t.elapsed() > Duration::from_secs(5)).unwrap_or(false) {
            break;
        }
    }
    info!("close calls: {} health readings", close.readings);
    for m in close.poll(f64::INFINITY) {
        info!("{} at {:.1} s", m.label(), m.t);
        tracker.add_event(Kind::CloseCall, m.t, &m.label());
    }
    if let Some(h) = hud.take() {
        h.close();
    }
    set(status, |s| s.state = "saving".into());
    let start_hns = rec.stats.start_hns.load(SeqCst);
    let duration = rec.elapsed();
    let tracks: Vec<String> = {
        let a = &cfg.audio;
        let mut v = vec!["Video".to_string()];
        for (on, n) in [(a.mix, "Mix"), (a.game, "Game"), (a.desktop, "Desktop"), (a.mic, "Mic")] {
            if on {
                v.push(n.into());
            }
        }
        v
    };
    overlay_stop.store(true, SeqCst);
    drop(key_watch);
    if cfg.key_presses && start_hns != 0 {
        keys.step(now_hns(), start_hns, &rec.stats.jumps, true);
        info!("{} key presses saved", keys.count);
    }
    let path = rec.stop()?;
    let secs = |q: i64| (q - start_hns) as f64 / 1e7;
    presses.extend(controls.ult_presses.lock().unwrap().drain(..));
    let ult_checks: Vec<UltCheck> = presses
        .iter()
        .map(|&p| {
            let cast = casts.iter().find(|c| c.0 == p);
            UltCheck { t: secs(p), before: None, after: None, ult: cast.is_some(), cooldown_after: cast.map(|c| (c.1 - p) as f64 / 1e7), shop: cast.is_some_and(|c| c.2) }
        })
        .collect();
    let rounds = if tracker.is_arena() {
        let c = clock;
        let to_video = |gt: f64| (c.to_hns(gt) - start_hns) as f64 / 1e7;
        let fights = fight_spans(&phases, duration);
        if fights.is_empty() {
            tracker.arena_rounds(to_video)
        } else {
            tracker.arena_rounds_seen(&fights, to_video)
        }
    } else {
        Vec::new()
    };
    // Arena names come after the game, from the League client's match timeline (lcu.rs).
    let mut events = tracker.events.clone();
    events.retain(|e| e.t >= 0.0 && e.t <= duration + 1.0);
    for r in &rounds {
        let label = match &r.arena {
            _ if r.bye => format!("Round {} · Bye", r.n),
            Some(a) => format!("Round {} · {a}", r.n),
            None => format!("Round {}", r.n),
        };
        events.push(Event { kind: Kind::RoundStart, t: r.start, game_time: None, label, id: None, round: Some(r.n) });
        events.push(Event { kind: Kind::RoundEnd, t: r.end, game_time: None, label: format!("Round {} end", r.n), id: None, round: Some(r.n) });
    }
    Tracker::assign_rounds(&mut events, &rounds);
    events.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
    let (k, d, a) = tracker.kda();
    let info = MatchInfo {
        version: 1,
        started,
        mode: mode_name(&mode),
        game_mode: mode.clone(),
        champion: tracker.champion.clone(),
        partner: if tracker.is_arena() { tracker.partner() } else { None },
        teammates: if tracker.is_arena() { tracker.teammates() } else { Vec::new() },
        riot_id: tracker.riot_id.clone(),
        game_id: *game_id.lock().unwrap(),
        duration,
        result: tracker.result.clone(),
        kda: [k, d, a],
        video: "match.mp4".into(),
        tracks,
        events,
        rounds,
        favorite: false,
        size_bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
        ult_checks,
        ult_cooldowns: cooldown_starts.iter().map(|&q| secs(q)).collect(),
        spell_checks: flash.checks(controls.spell_presses.lock().unwrap().drain(..), secs),
    };
    write_match(&folder, &info)?;
    // Give the folder a readable name now that mode and champion are known.
    let pretty = cfg.root.join(safe_name(&format!("{} {} {}", folder_stamp, info.mode, info.champion)));
    // A virus scanner or the overlay log can hold a file open for a moment, so try for 3 s.
    let mut final_folder = folder.clone();
    if pretty != folder {
        for attempt in 1..=6 {
            match std::fs::rename(&folder, &pretty) {
                Ok(()) => {
                    final_folder = pretty;
                    break;
                }
                Err(e) if attempt == 6 => warn!("could not rename {}: {e}", folder.display()),
                Err(_) => std::thread::sleep(Duration::from_millis(500)),
            }
        }
    }
    info!("saved {}", final_folder.display());
    let c = crate::library::cleanup(&cfg.root, &cfg.storage, Some(&final_folder));
    info!("library uses {:.1} GB of {:.1} GB", c.usage_bytes as f64 / 1e9, cfg.storage.quota_bytes as f64 / 1e9);
    set(status, |s| s.last_saved = Some(final_folder.display().to_string()));
    if info.game_mode == "CHERRY" {
        crate::lcu::spawn_label_arenas(final_folder);
    }
    Ok(())
}

/// Fight phases as (start, end) video seconds; a fight still running at the end lasts to `duration`.
fn fight_spans(phases: &[(f64, crate::tap::Phase)], duration: f64) -> Vec<(f64, f64)> {
    use crate::tap::Phase;
    let mut out = Vec::new();
    for (i, (t, p)) in phases.iter().enumerate() {
        if *p == Phase::Fight {
            let end = phases[i + 1..].iter().find(|x| x.1 == Phase::Shop).map(|x| x.0).unwrap_or(duration);
            out.push((t.max(0.0), end.min(duration)));
        }
    }
    out
}

fn open_hud(rec: &Recording, window: &WindowInfo, tracker: &Tracker, secs: f64) -> Result<crate::hud::Hud> {
    use crate::hud::{Hud, HudOptions, Marker, MarkerKind};
    let snap = rec.snapshot(secs)?;
    let mut r = windows::Win32::Foundation::RECT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(window.hwnd(), &mut r);
    }
    let mut o = HudOptions::over_window(r);
    for e in &tracker.events {
        let t = e.t - snap.start_secs;
        if t < 0.0 || t > snap.duration {
            continue;
        }
        let kind = match e.kind {
            Kind::Kill | Kind::Multikill | Kind::FirstBlood => MarkerKind::Kill,
            Kind::Death => MarkerKind::Death,
            Kind::Assist => MarkerKind::Assist,
            Kind::Ultimate => MarkerKind::Ult,
            Kind::Flash => MarkerKind::Flash,
            _ => MarkerKind::Other,
        };
        o.markers.push(Marker { t, kind });
    }
    Hud::open(snap, o)
}

pub fn write_match(folder: &Path, info: &MatchInfo) -> Result<()> {
    let tmp = folder.join("match.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(info)?)?;
    std::fs::rename(&tmp, folder.join("match.json"))?;
    Ok(())
}

pub fn read_match(folder: &Path) -> Result<MatchInfo> {
    Ok(serde_json::from_slice(&std::fs::read(folder.join("match.json"))?)?)
}

/// This process's CPU time and wall clock (100 ns units), working set and private bytes.
pub fn proc_usage() -> (u64, u64, u64, u64) {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    unsafe {
        let p = GetCurrentProcess();
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let _ = GetProcessTimes(p, &mut c, &mut e, &mut k, &mut u);
        let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
        let _ = GetProcessMemoryInfo(p, &mut m as *mut _ as *mut PROCESS_MEMORY_COUNTERS, std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32);
        let wall = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64 / 100).unwrap_or(0);
        (ft(k) + ft(u), wall, m.WorkingSetSize as u64, m.PrivateUsage as u64)
    }
}

/// Every 10 s while a game is on (every minute while idle), appends this process's CPU and RAM and
/// the recorder state to <root>\_tests\perf.csv (local only; for comparing against other recorders).
pub fn spawn_perf_log(root: PathBuf, status: Arc<Mutex<LiveStatus>>) {
    let perf_path = root.join("_tests").join("perf.csv");
    let st = status;
    let _ = std::thread::Builder::new().name("nr-perf".into()).spawn(move || {
        use std::io::Write;
        let _ = std::fs::create_dir_all(perf_path.parent().unwrap());
        let new_file = !perf_path.exists();
        let mut perf = std::fs::OpenOptions::new().create(true).append(true).open(&perf_path).ok();
        if new_file {
            if let Some(f) = perf.as_mut() {
                let _ = f.write_all(b"unix,state,elapsed_s,cpu_pct_of_one_core,cpu_pct_of_all,working_set_mb,private_mb,file_mb\n");
            }
        }
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
        let mut last = proc_usage();
        let mut idle_steps = 0;
        loop {
            std::thread::sleep(Duration::from_secs(10));
            let s: LiveStatus = st.lock().unwrap().clone();
            let idle = matches!(s.state.as_str(), "idle" | "");
            // Idle rows cover a minute each (the first row after a game ends covers the rest of it).
            if idle {
                idle_steps += 1;
                if idle_steps < 6 {
                    continue;
                }
            }
            idle_steps = 0;
            let now = proc_usage();
            let cpu = (now.0 - last.0) as f64 / (now.1 - last.1).max(1) as f64 * 100.0;
            last = now;
            if !idle {
                log::info!("{} {} {} {:.0} s  K/D/A {}/{}/{}  rounds {}  {:.0} MB  frames repeated {} late {} | CPU {:.1}% of one core, RAM {:.0} MB", s.state, s.mode, s.champion, s.elapsed, s.kda[0], s.kda[1], s.kda[2], s.rounds, s.bytes as f64 / 1e6, s.repeated, s.late, cpu, now.2 as f64 / 1e6);
            }
            if let Some(f) = perf.as_mut() {
                let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                // One write per row (a File is unbuffered: writeln! would write each piece separately).
                let row = format!("{unix},{},{:.0},{:.2},{:.3},{:.1},{:.1},{:.1}\n", if idle { "idle" } else { &s.state }, s.elapsed, cpu, cpu / cores, now.2 as f64 / 1e6, now.3 as f64 / 1e6, s.bytes as f64 / 1e6);
                let _ = f.write_all(row.as_bytes());
            }
        }
    });
}

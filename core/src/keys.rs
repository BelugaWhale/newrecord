//! Ability and item key presses, saved with the recording so replays can show them to the frame.
//!
//! Each press is kept as its action (Q, Flash's slot, item 3), not as the raw key: League's own
//! settings files say which key does what, so remapped keys work. Presses come from Raw Input
//! (crate::hotkeys), stamped on arrival on the QPC clock, the clock of the video frames.
//!
//! "Shown" is when the game showed the press: the action's icon in League's HUD changes from one
//! frame to the next (Illaoi, Rengar: 57-100 ms after most presses on a 19 ms ping; longer when the
//! cast had to wait for another). It is read from our own captured picture (crate::tap), and only
//! for the HUD size the icons are placed for.
//!
//! `keys.jsonl` beside the video, one line each, times in video seconds:
//!   {"v":1,"keys":{"Q":"Q","1":"1","4":"5","ward":"4"},"shown":true}   the player's keys (again if changed)
//!   {"t":803.2831,"up":803.4021,"k":"R","shown":803.349}

use crate::tap::{Jump, Jumps, Region};
use log::{info, warn};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

pub const FILE: &str = "keys.jsonl";

/// The actions, by name and the end of League's event names: evtCastSpell1, evtSmartCastItem3, ...
pub const SLOTS: [(&str, &str); 15] = [
    ("Q", "Spell1"),
    ("W", "Spell2"),
    ("E", "Spell3"),
    ("R", "Spell4"),
    ("D", "AvatarSpell1"),
    ("F", "AvatarSpell2"),
    ("1", "Item1"),
    ("2", "Item2"),
    ("3", "Item3"),
    ("4", "Item4"),
    ("5", "Item5"),
    ("6", "Item6"),
    ("ward", "VisionItem"),
    ("role", "RoleBound"),
    ("recall", "Item7"),
];
pub const R: usize = 3;
pub const D: usize = 4;
pub const F: usize = 5;

/// The slots whose HUD icon is watched (the first ones of `SLOTS`), on 1920x1080 at HUD scale 0.21.
pub const ICONS: [Region; 13] = [
    icon(-148.0, 1002.0, 30.0),
    icon(-99.0, 1002.0, 30.0),
    icon(-50.0, 1002.0, 30.0),
    icon(-1.0, 1002.0, 30.0),
    icon(48.0, 999.0, 22.0),
    icon(85.0, 999.0, 22.0),
    icon(140.0, 996.0, 20.0),
    icon(175.5, 996.0, 20.0),
    icon(211.0, 996.0, 20.0),
    icon(140.0, 1030.0, 20.0),
    icon(175.5, 1030.0, 20.0),
    icon(211.0, 1030.0, 20.0),
    icon(246.0, 998.0, 18.0),
];

const fn icon(dx: f32, cy: f32, size: f32) -> Region {
    Region { dx: dx / 1080.0, cy: cy / 1080.0, size: size / 1080.0 }
}

const CTRL: u8 = 1;
const ALT: u8 = 2;
const SHIFT: u8 = 4;
const VK_RETURN: u32 = 0x0D;
const VK_ESCAPE: u32 = 0x1B;

/// What one key (with its modifiers) does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    Slot(usize),
    OpenChat,
    /// Something else in the game (level up, an emote, a ping).
    Other,
}

/// League's key bindings.
#[derive(Clone, Debug, PartialEq)]
pub struct Bindings {
    map: BTreeMap<(u32, u8), Does>,
    /// What each slot's key is called, for the display ("" = not bound).
    pub labels: Vec<String>,
}

impl Default for Bindings {
    /// League's default keys.
    fn default() -> Self {
        Self::from_events(&BTreeMap::new(), false)
    }
}

const DEFAULTS: [&str; 15] = ["[q]", "[w]", "[e]", "[r]", "[d]", "[f]", "[1]", "[2]", "[3]", "[5]", "[6]", "[7]", "[4]", "[v]", "[b]"];
/// The WASD control scheme's own defaults, where they differ.
const WASD_DEFAULTS: [(usize, &str); 3] = [(0, "[Button 2]"), (1, "[Shift]"), (4, "[q]")];

impl Bindings {
    /// From League's event names and values (`evtCastSpell1` = `[q]`); events that aren't there keep
    /// League's defaults.
    pub fn from_events(ev: &BTreeMap<String, String>, wasd: bool) -> Self {
        let mut map = BTreeMap::new();
        let mut labels = vec![String::new(); SLOTS.len()];
        // The plain cast first, then the variants (smart cast, self cast...): the first one names the key.
        for (i, (_, end)) in SLOTS.iter().enumerate() {
            let plain = if end.contains("Item") { format!("evtUse{end}") } else { format!("evtCast{end}") };
            let default = WASD_DEFAULTS.iter().find(|d| wasd && d.0 == i).map_or(DEFAULTS[i], |d| d.1);
            let mut values = vec![ev.get(&plain).map(String::as_str).unwrap_or(default)];
            for how in ["NormalCast", "SmartCast", "SmartCastWithIndicator", "SelfCast", "SmartPlusSelfCast", "SmartPlusSelfCastWithIndicator"] {
                if let Some(v) = ev.get(&format!("evt{how}{end}")) {
                    values.push(v);
                }
            }
            for (name, mods, vk) in values.into_iter().flat_map(combos) {
                map.entry((vk, mods)).or_insert(Does::Slot(i));
                if labels[i].is_empty() {
                    labels[i] = label(&name, mods);
                }
            }
        }
        for e in ["evtOpenChat", "evtOpenChatAll"] {
            let default = if e == "evtOpenChat" { "[Return]" } else { "[Shift][Return]" };
            for (_, mods, vk) in combos(ev.get(e).map(String::as_str).unwrap_or(default)) {
                map.entry((vk, mods)).or_insert(Does::OpenChat);
            }
        }
        // Any other use of a key with Ctrl, Alt or Shift: Ctrl+Q levels Q up, it casts nothing.
        for i in 0..4 {
            if !ev.contains_key(&format!("evtLevelSpell{}", i + 1)) {
                for (_, mods, vk) in combos(["[Ctrl][q]", "[Ctrl][w]", "[Ctrl][e]", "[Ctrl][r]"][i]) {
                    map.entry((vk, mods)).or_insert(Does::Other);
                }
            }
        }
        for v in ev.values() {
            for (_, mods, vk) in combos(v).into_iter().filter(|c| c.1 != 0) {
                map.entry((vk, mods)).or_insert(Does::Other);
            }
        }
        Self { map, labels }
    }

    /// What a press does: the exact combination if League has one, else the key alone (Shift held for
    /// something else doesn't stop a cast).
    fn does(&self, vk: u32, mods: u8) -> Option<Does> {
        let own = match vk {
            0x10 => SHIFT,
            0x11 => CTRL,
            0x12 => ALT,
            _ => 0,
        };
        let mods = mods & !own;
        self.map.get(&(vk, mods)).or_else(|| self.map.get(&(vk, 0))).copied()
    }

    pub fn slot(&self, vk: u32, mods: u8) -> Option<usize> {
        match self.does(vk, mods) {
            Some(Does::Slot(i)) => Some(i),
            _ => None,
        }
    }

    /// The keys to watch: those of the slots, and the ones that open and close the chat.
    pub fn keys(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.map.iter().filter(|m| *m.1 != Does::Other).map(|m| m.0 .0).collect();
        v.extend([VK_RETURN, VK_ESCAPE]);
        v.sort();
        v.dedup();
        v
    }

    fn header(&self, shown: bool) -> Value {
        let keys: serde_json::Map<String, Value> = SLOTS.iter().zip(&self.labels).filter(|s| !s.1.is_empty()).map(|(s, l)| (s.0.into(), json!(l))).collect();
        json!({"v": 1, "keys": keys, "shown": shown})
    }
}

/// `[Alt][r],[c]` as (key name, modifiers, virtual key) for each combination.
fn combos(v: &str) -> Vec<(String, u8, u32)> {
    let mut out = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut take = |names: &mut Vec<String>| {
        let Some(key) = names.pop() else { return };
        let mods = names.drain(..).fold(0, |m, n| m | modifier(&n));
        if let Some(vk) = virtual_key(&key) {
            out.push((key, mods, vk));
        }
    };
    let mut c = v.chars().peekable();
    while let Some(ch) = c.next() {
        match ch {
            '[' => {
                let mut name = String::new();
                while let Some(ch) = c.next() {
                    // "[]]" is the key ].
                    if ch == ']' && !(name.is_empty() && c.peek() == Some(&']')) {
                        break;
                    }
                    name.push(ch);
                }
                names.push(name);
            }
            ',' => take(&mut names),
            _ => {}
        }
    }
    take(&mut names);
    out
}

fn plain(name: &str) -> String {
    name.chars().filter(|c| !c.is_whitespace() && *c != '_').collect::<String>().to_ascii_lowercase()
}

fn modifier(name: &str) -> u8 {
    match plain(name).trim_start_matches("left").trim_start_matches("right") {
        "ctrl" | "control" | "lctrl" | "rctrl" => CTRL,
        "alt" | "lalt" | "ralt" => ALT,
        "shift" | "lshift" | "rshift" => SHIFT,
        _ => 0,
    }
}

/// League's key name as a Windows virtual key.
fn virtual_key(name: &str) -> Option<u32> {
    let mut one = name.chars();
    if let (Some(c), None) = (one.next(), one.next()) {
        if c.is_ascii_alphanumeric() {
            return Some(c.to_ascii_uppercase() as u32);
        }
        // Where the sign is depends on the keyboard layout.
        let k = u16::try_from(c as u32).map(|c| unsafe { windows::Win32::UI::Input::KeyboardAndMouse::VkKeyScanW(c) }).unwrap_or(-1);
        return (k != -1).then_some((k & 0xff) as u32);
    }
    let n = plain(name);
    match modifier(name) {
        SHIFT => return Some(0x10),
        CTRL => return Some(0x11),
        ALT => return Some(0x12),
        _ => {}
    }
    let number = |p: &str| n.strip_prefix(p).and_then(|d| d.parse::<u32>().ok());
    if let Some(b) = number("button").or_else(|| number("mouse")) {
        return [1, 2, 4, 5, 6].get((b as usize).checked_sub(1)?).copied();
    }
    if let Some(f) = number("f").filter(|f| (1..=24).contains(f)) {
        return Some(0x6F + f);
    }
    if let Some(d) = number("num").or_else(|| number("numpad")).filter(|d| *d <= 9) {
        return Some(0x60 + d);
    }
    Some(match n.as_str() {
        "space" | "spacebar" => 0x20,
        "tab" => 0x09,
        "return" | "enter" | "numenter" | "numreturn" => VK_RETURN,
        "esc" | "escape" => VK_ESCAPE,
        "backspace" => 0x08,
        "capslock" | "caps" => 0x14,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" | "pgdown" => 0x22,
        "leftarrow" => 0x25,
        "uparrow" => 0x26,
        "rightarrow" => 0x27,
        "downarrow" => 0x28,
        "num*" => 0x6A,
        "num+" => 0x6B,
        "num-" => 0x6D,
        "num." => 0x6E,
        "num/" => 0x6F,
        _ => return None,
    })
}

/// A key's name on the display: "Q", "Shift+Q", "M4" (mouse button 4).
fn label(name: &str, mods: u8) -> String {
    let n = plain(name);
    let key = if let Some(b) = n.strip_prefix("button") {
        format!("M{b}")
    } else if modifier(name) != 0 {
        n.trim_start_matches(['l', 'r']).replacen("eft", "", 1).replacen("ight", "", 1).to_uppercase()
    } else {
        match n.as_str() {
            "return" => "ENTER".into(),
            "capslock" => "CAPS".into(),
            _ if n.ends_with("arrow") => match n.as_str() {
                "uparrow" => "↑",
                "downarrow" => "↓",
                "leftarrow" => "←",
                _ => "→",
            }
            .into(),
            _ => name.to_uppercase(),
        }
    };
    let mut s = String::new();
    for (m, t) in [(CTRL, "Ctrl+"), (ALT, "Alt+"), (SHIFT, "Shift+")] {
        if mods & m != 0 {
            s.push_str(t);
        }
    }
    s + &key
}

/// The bindings in League's settings files, and when those last changed. PersistedSettings.json is the
/// player's own (the client refreshes it at each start); input.ini is the game's copy.
pub struct Source {
    dir: PathBuf,
    changed: [Option<SystemTime>; 3],
}

const FILES: [&str; 3] = ["PersistedSettings.json", "input.ini", "game.cfg"];

impl Source {
    pub fn league() -> Self {
        Self::new(crate::lcu::install_dir().join("Config"))
    }

    fn new(dir: PathBuf) -> Self {
        Self { dir, changed: [None; 3] }
    }

    /// The bindings, if a file changed since the last call (always the first time).
    pub fn read(&mut self) -> Option<Bindings> {
        let now = FILES.map(|f| std::fs::metadata(self.dir.join(f)).and_then(|m| m.modified()).ok());
        if now == self.changed && now.iter().any(Option::is_some) {
            return None;
        }
        self.changed = now;
        let text = |i: usize| std::fs::read_to_string(self.dir.join(FILES[i])).ok();
        let wasd = text(2).is_some_and(|t| t.lines().any(|l| l.trim() == "WASD=1"));
        let mut s = text(0).and_then(|t| persisted(&t)).or_else(|| text(1).map(|t| ini(&t))).unwrap_or_else(|| {
            warn!("no League key settings in {}: using League's default keys", self.dir.display());
            Default::default()
        });
        let mut ev = if wasd { BTreeMap::new() } else { s.remove("GameEvents").unwrap_or_default() };
        if wasd {
            // The WASD scheme has its own keys; what isn't listed there is at that scheme's defaults.
            for (k, v) in s.remove("WASD").unwrap_or_default() {
                ev.insert(if k.starts_with("evt") { k } else { format!("evt{k}") }, v);
            }
        }
        Some(Bindings::from_events(&ev, wasd))
    }
}

type Sections = BTreeMap<String, BTreeMap<String, String>>;

fn ini(t: &str) -> Sections {
    let mut s = Sections::new();
    let mut at = String::new();
    for l in t.lines().map(str::trim) {
        if let Some(n) = l.strip_prefix('[').and_then(|l| l.strip_suffix(']')).filter(|_| !l.contains('=')) {
            at = n.to_string();
        } else if let Some((k, v)) = l.split_once('=') {
            s.entry(at.clone()).or_default().insert(k.trim().into(), v.trim().into());
        }
    }
    s
}

fn persisted(t: &str) -> Option<Sections> {
    let j: Value = serde_json::from_str(t).ok()?;
    let f = j["files"].as_array()?.iter().find(|f| f["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case("input.ini")))?;
    let mut s = Sections::new();
    for x in f["sections"].as_array()? {
        let e = s.entry(x["name"].as_str()?.to_string()).or_default();
        for v in x["settings"].as_array()? {
            if let (Some(k), Some(v)) = (v["name"].as_str(), v["value"].as_str()) {
                e.insert(k.into(), v.into());
            }
        }
    }
    s.contains_key("GameEvents").then_some(s)
}

/// A key going down or up, as it comes from Raw Input.
#[derive(Clone, Copy, Debug)]
pub struct KeyEvent {
    pub vk: u32,
    pub down: bool,
    /// Ctrl 1, Alt 2, Shift 4, as held at that moment.
    pub mods: u8,
    /// QPC, 100 ns.
    pub t: i64,
}

#[derive(Clone, Debug)]
struct Press {
    slot: usize,
    vk: u32,
    t: i64,
    up: Option<i64>,
    shown: Option<i64>,
    /// Pressed while the chat looked open: kept only if the game showed it.
    typed: bool,
}

/// The icon changed this much between two frames (mean difference per channel): a cast gives 30-100,
/// a cooldown's ticking number under 14.
const JUMP: f32 = 22.0;
/// The game shows a press this long after it (QPC 100 ns).
const SOONEST: i64 = 200_000;
const LATEST: i64 = 6_000_000;
/// This many icons changing in one frame is the screen (death, a blackout), not a cast.
const TOGETHER: usize = 5;
/// A press is written once it is this old, and released.
const SETTLE: i64 = 15_000_000;
/// The longest a key is taken to be held: after that its release was missed (alt-tab).
const HELD: i64 = 100_000_000;
/// The chat is taken to be closed again this long after its last key.
const CHAT: i64 = 150_000_000;

/// Turns key events and icon changes into presses.
#[derive(Default)]
pub struct Presses {
    open: Vec<Press>,
    /// Since when the chat looks open (moved on by each key typed into it).
    chat: Option<i64>,
}

impl Presses {
    pub fn key(&mut self, b: &Bindings, e: KeyEvent) {
        if !e.down {
            if let Some(p) = self.open.iter_mut().rev().find(|p| p.vk == e.vk && p.up.is_none()) {
                p.up = Some(e.t);
            }
            return;
        }
        if self.chat.is_some_and(|c| e.t - c > CHAT) {
            self.chat = None;
        }
        match b.does(e.vk, e.mods) {
            _ if e.vk == VK_ESCAPE => self.chat = None,
            // The same key sends the message and closes the chat.
            _ if self.chat.is_some() && e.vk == VK_RETURN => self.chat = None,
            Some(Does::OpenChat) => self.chat = Some(e.t),
            Some(Does::Slot(slot)) => {
                if let Some(c) = self.chat.as_mut() {
                    *c = e.t;
                }
                self.open.push(Press { slot, vk: e.vk, t: e.t, up: None, shown: None, typed: self.chat.is_some() });
            }
            _ => {}
        }
    }

    /// Gives icon changes (in time order) to the presses that caused them.
    pub fn jumps(&mut self, jumps: &[Jump]) {
        for frame in jumps.chunk_by(|a, b| a.t == b.t) {
            let big: Vec<&Jump> = frame.iter().filter(|j| j.size >= JUMP).collect();
            if big.len() >= TOGETHER {
                continue;
            }
            // A cast can grey out other abilities in the same frame, so only the last press gets it: of
            // each slot the last press that is old enough, and of those the last one.
            let Some(i) = big
                .iter()
                .filter(|j| j.used)
                .filter_map(|j| self.open.iter().rposition(|p| p.slot == j.region && (SOONEST..=LATEST).contains(&(j.t - p.t))))
                .max()
            else {
                continue;
            };
            if self.open[i].shown.is_some() {
                continue;
            }
            self.open[i].shown = Some(frame[0].t);
            // The game took a key we thought was typed: the chat was closed after all.
            if self.open[i].typed {
                self.open[i..].iter_mut().for_each(|p| p.typed = false);
                self.chat = None;
            }
        }
    }

    /// The presses that are complete at `now`, oldest first.
    fn done(&mut self, now: i64) -> Vec<Press> {
        for p in self.open.iter_mut().filter(|p| p.up.is_none() && now - p.t > HELD) {
            p.up = Some(p.t);
        }
        // In order: a press still held keeps the later ones back.
        let n = self.open.iter().position(|p| p.up.is_none() || now - p.t < SETTLE).unwrap_or(self.open.len());
        self.open.drain(..n).filter(|p| !p.typed).collect()
    }
}

/// A saved press, for the replay: the player's key for it, and when it went down and up (video seconds).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Saved {
    pub t: f64,
    pub up: f64,
    pub key: String,
}

/// The presses saved with a game, in time order.
pub fn load(folder: &Path) -> Vec<Saved> {
    std::fs::read_to_string(folder.join(FILE)).map(|t| parse(&t)).unwrap_or_default()
}

fn parse(text: &str) -> Vec<Saved> {
    let mut keys = Value::Null;
    let mut out = Vec::new();
    for mut v in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        if v["keys"].is_object() {
            keys = v["keys"].take();
        } else if let (Some(t), Some(k)) = (v["t"].as_f64(), v["k"].as_str()) {
            out.push(Saved { t, up: v["up"].as_f64().unwrap_or(t), key: keys[k].as_str().unwrap_or(k).to_string() });
        }
    }
    out.sort_by(|a, b| a.t.total_cmp(&b.t));
    out
}

/// Saves one game's presses.
pub struct KeyLog {
    pub bindings: Arc<RwLock<Bindings>>,
    source: Source,
    events: Arc<Mutex<Vec<KeyEvent>>>,
    presses: Presses,
    path: PathBuf,
    shown: bool,
    last_jump: i64,
    wrote_header: bool,
    pub count: usize,
}

impl KeyLog {
    pub fn new(folder: &Path, shown: bool) -> Self {
        let mut source = Source::league();
        let b = source.read().unwrap_or_default();
        info!("League keys: {}", SLOTS.iter().zip(&b.labels).map(|(s, l)| format!("{}={l}", s.0)).collect::<Vec<_>>().join(" "));
        Self { bindings: Arc::new(RwLock::new(b)), source, events: Arc::default(), presses: Presses::default(), path: folder.join(FILE), shown, last_jump: 0, wrote_header: false, count: 0 }
    }

    /// Where the key watch puts its events.
    pub fn events(&self) -> Arc<Mutex<Vec<KeyEvent>>> {
        self.events.clone()
    }

    /// Reads the bindings again if the player changed them; true if they did.
    pub fn reload(&mut self) -> bool {
        let Some(b) = self.source.read() else { return false };
        if b == *self.bindings.read().unwrap() {
            return false;
        }
        info!("League keys changed");
        *self.bindings.write().unwrap() = b;
        self.wrote_header = false;
        true
    }

    /// Takes what came in since the last call and writes the presses that are complete.
    /// `last`: the game is over, so write everything.
    pub fn step(&mut self, now: i64, start: i64, jumps: &Jumps, last: bool) {
        let new: Vec<KeyEvent> = std::mem::take(&mut *self.events.lock().unwrap());
        {
            let b = self.bindings.read().unwrap();
            new.into_iter().for_each(|e| self.presses.key(&b, e));
        }
        let j = jumps.since(self.last_jump);
        if let Some(l) = j.last() {
            self.last_jump = l.t;
        }
        self.presses.jumps(&j);
        let done = self.presses.done(if last { i64::MAX / 2 } else { now });
        if done.is_empty() && self.wrote_header {
            return;
        }
        let secs = |q: i64| ((q - start) as f64 / 1e3).round() / 1e4;
        let mut text = String::new();
        if !self.wrote_header {
            text += &format!("{}\n", self.bindings.read().unwrap().header(self.shown));
        }
        for p in done.iter().filter(|p| p.t >= start) {
            let mut v = json!({"t": secs(p.t), "up": secs(p.up.unwrap_or(p.t)), "k": SLOTS[p.slot].0});
            if let Some(s) = p.shown {
                v["shown"] = json!(secs(s));
            }
            text += &format!("{v}\n");
            self.count += 1;
        }
        let r = std::fs::OpenOptions::new().create(true).append(true).open(&self.path).and_then(|mut f| f.write_all(text.as_bytes()));
        match r {
            Ok(()) => self.wrote_header = true,
            Err(e) => warn!("{}: {e}", self.path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(list: &[(&str, &str)]) -> BTreeMap<String, String> {
        list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn vk(c: char) -> u32 {
        c as u32
    }

    #[test]
    fn values() {
        let k = |v: &str| combos(v).into_iter().map(|c| (c.1, c.2)).collect::<Vec<_>>();
        assert_eq!(k("[q]"), [(0, vk('Q'))]);
        assert_eq!(k("[Alt][r],"), [(ALT, vk('R'))]);
        assert_eq!(k("[a],[x]"), [(0, vk('A')), (0, vk('X'))]);
        assert_eq!(k("[Ctrl][Button 4],[Num0],[F5],[Space]"), [(CTRL, 5), (0, 0x60), (0, 0x74), (0, 0x20)]);
        assert!(k("[<Unbound>]").is_empty() && k("").is_empty() && k("[<Unbound>],[<Unbound>]").is_empty());
        assert_eq!(k("[,],[]]").len(), 2);
        assert_eq!(k("[Shift]"), [(0, 0x10)]);
    }

    #[test]
    fn defaults_are_leagues() {
        let b = Bindings::default();
        assert_eq!(b.labels, ["Q", "W", "E", "R", "D", "F", "1", "2", "3", "5", "6", "7", "4", "V", "B"]);
        assert_eq!(b.slot(vk('Q'), 0), Some(0));
        assert_eq!(b.slot(vk('Q'), SHIFT), Some(0));
        assert_eq!(b.slot(vk('Q'), CTRL), None, "Ctrl+Q levels Q up");
        assert_eq!(b.slot(vk('5'), 0), Some(9));
    }

    #[test]
    fn remapped_keys_keep_their_action() {
        let b = Bindings::from_events(&ev(&[("evtCastSpell1", "[Button 4]"), ("evtCastSpell4", "[t]"), ("evtUseItem1", "[q],[c]"), ("evtSelfCastSpell1", "[Alt][q]"), ("evtEmoteDance", "[Ctrl][t]"), ("evtUseItem2", "[<Unbound>]")]), false);
        assert_eq!((b.slot(5, 0), b.slot(vk('T'), 0), b.slot(vk('R'), 0)), (Some(0), Some(R), None));
        assert_eq!((b.slot(vk('Q'), 0), b.slot(vk('C'), 0), b.slot(vk('Q'), ALT)), (Some(6), Some(6), Some(0)));
        assert_eq!(b.slot(vk('T'), CTRL), None);
        assert_eq!((b.labels[0].as_str(), b.labels[3].as_str(), b.labels[7].as_str()), ("M4", "T", ""));
        assert!(b.keys().contains(&5) && b.keys().contains(&VK_RETURN));
    }

    #[test]
    fn wasd_has_its_own_keys() {
        let b = Bindings::from_events(&BTreeMap::new(), true);
        assert_eq!((b.slot(2, 0), b.slot(0x10, SHIFT), b.slot(vk('Q'), 0), b.slot(vk('W'), 0)), (Some(0), Some(1), Some(D), None));
        assert_eq!((b.labels[0].as_str(), b.labels[1].as_str()), ("M2", "SHIFT"));
        // R while Shift (the W ability there) is held is still R.
        assert_eq!(b.slot(vk('R'), SHIFT), Some(R));
    }

    #[test]
    fn both_files_read_the_same() {
        let a = ini("[GameEvents]\r\nevtCastSpell1=[x]\r\nevtScroll=[[]\r\n\r\n[WASD]\r\nevtCastSpell1=[z]\r\n");
        let b = persisted(r#"{"files":[{"name":"Game.cfg","sections":[]},{"name":"Input.ini","sections":[{"name":"GameEvents","settings":[{"name":"evtCastSpell1","value":"[x]"},{"name":"evtScroll","value":"[[]"}]},{"name":"WASD","settings":[{"name":"evtCastSpell1","value":"[z]"}]}]}]}"#).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn saved_presses_load_with_the_players_keys() {
        let dir = std::env::temp_dir().join(format!("nr-keys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join(FILE));
        let b = Bindings::from_events(&ev(&[("evtCastSpell1", "[Button 4]")]), false);
        let mut log = KeyLog { bindings: Arc::new(RwLock::new(b)), source: Source::new(dir.clone()), events: Arc::default(), presses: Presses::default(), path: dir.join(FILE), shown: true, last_jump: 0, wrote_header: false, count: 0 };
        let start = 5000 * MS;
        for (vk, t) in [(5, 6000), (0x52, 6500), (5, 4000)] {
            for (down, t) in [(true, t), (false, t + 100)] {
                log.events.lock().unwrap().push(KeyEvent { vk, down, mods: 0, t: t * MS });
            }
        }
        log.step(7000 * MS, start, &Jumps::default(), false);
        log.step(7000 * MS, start, &Jumps::default(), true);
        // A press from before the video isn't saved; a new key counts from its own line on.
        assert_eq!(load(&dir), [Saved { t: 1.0, up: 1.1, key: "M4".into() }, Saved { t: 1.5, up: 1.6, key: "R".into() }]);
        assert_eq!(log.count, 2);
        let two = "{\"v\":1,\"keys\":{\"Q\":\"Q\"}}\n{\"t\":1,\"up\":2,\"k\":\"Q\"}\n{\"v\":1,\"keys\":{\"Q\":\"X\"}}\n{\"t\":3,\"k\":\"Q\"}\n{\"t\":4,";
        assert_eq!(parse(two).into_iter().map(|p| (p.key, p.up)).collect::<Vec<_>>(), [("Q".to_string(), 2.0), ("X".to_string(), 3.0)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Prints the keys League's settings give on this PC: cargo test this_pcs_keys -- --ignored --nocapture
    #[test]
    #[ignore]
    fn this_pcs_keys() {
        let mut s = Source::league();
        let b = s.read().unwrap();
        println!("{}: {}", s.dir.display(), b.header(true));
        assert!(s.dir.join(FILES[0]).exists() && s.read().is_none());
    }

    const MS: i64 = 10_000;

    fn jump(region: usize, ms: i64, size: f32) -> Jump {
        Jump { region, t: ms * MS, size, used: true }
    }

    fn press(p: &mut Presses, b: &Bindings, c: u32, t: i64) {
        p.key(b, KeyEvent { vk: c, down: true, mods: 0, t });
        p.key(b, KeyEvent { vk: c, down: false, mods: 0, t: t + 80 * MS });
    }

    #[test]
    fn the_icon_change_goes_to_the_press_before_it() {
        let (b, mut p) = (Bindings::default(), Presses::default());
        for t in [1000, 1200, 1400] {
            press(&mut p, &b, vk('R'), t * MS);
        }
        press(&mut p, &b, vk('Q'), 1300 * MS);
        // R's icon changes 80 ms after its second press; a small tick, an icon getting ready and a
        // whole-screen change don't count.
        let mut j = vec![jump(R, 1280, 72.0), jump(0, 1380, 9.0), Jump { used: false, ..jump(0, 1390, 80.0) }];
        j.extend((0..6).map(|s| jump(s, 1500, 60.0)));
        p.jumps(&j);
        let seen = |d: Vec<Press>| d.iter().map(|p| (p.slot, p.t / MS, p.shown.map(|s| s / MS))).collect::<Vec<_>>();
        assert_eq!(seen(p.done(5000 * MS)), [(R, 1000, None), (R, 1200, Some(1280)), (R, 1400, None), (0, 1300, None)]);
        // R's cast greys out Q in the same frame: Q, pressed a little before, was not cast.
        press(&mut p, &b, vk('Q'), 6000 * MS);
        press(&mut p, &b, vk('R'), 6100 * MS);
        p.jumps(&[jump(0, 6180, 45.0), jump(R, 6180, 38.0)]);
        assert_eq!(seen(p.done(9000 * MS)), [(0, 6000, None), (R, 6100, Some(6180))]);
    }

    #[test]
    fn chat_is_not_casting() {
        let (b, mut p) = (Bindings::default(), Presses::default());
        press(&mut p, &b, VK_RETURN, 1000 * MS);
        press(&mut p, &b, vk('W'), 1500 * MS);
        press(&mut p, &b, vk('E'), 1700 * MS);
        press(&mut p, &b, VK_RETURN, 2000 * MS);
        press(&mut p, &b, vk('Q'), 2500 * MS);
        assert_eq!(p.done(9000 * MS).iter().map(|p| p.slot).collect::<Vec<_>>(), [0]);
        // Taken for open, but the game answers W: it was closed, so W and what follows count.
        press(&mut p, &b, VK_RETURN, 10_000 * MS);
        press(&mut p, &b, vk('E'), 10_500 * MS);
        press(&mut p, &b, vk('W'), 11_000 * MS);
        press(&mut p, &b, vk('Q'), 11_200 * MS);
        p.jumps(&[jump(1, 11_080, 60.0)]);
        press(&mut p, &b, vk('F'), 11_500 * MS);
        assert_eq!(p.done(19_000 * MS).iter().map(|p| p.slot).collect::<Vec<_>>(), [1, 0, F]);
    }

    #[test]
    fn a_held_key_waits_for_its_release() {
        let (b, mut p) = (Bindings::default(), Presses::default());
        p.key(&b, KeyEvent { vk: vk('Q'), down: true, mods: 0, t: 0 });
        assert!(p.done(30_000_000).is_empty());
        p.key(&b, KeyEvent { vk: vk('Q'), down: false, mods: 0, t: 40_000_000 });
        assert_eq!(p.done(50_000_000)[0].up, Some(40_000_000));
        // A release that never came.
        p.key(&b, KeyEvent { vk: vk('E'), down: true, mods: 0, t: 60_000_000 });
        assert_eq!(p.done(60_000_000 + HELD + 1).len(), 1);
    }
}

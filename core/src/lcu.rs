//! The League client's local API (LCU), read after a game to name each Arena round's arena.
//!
//! The client serves Riot's match timeline for finished games at
//! /lol-match-history/v1/game-timelines/<gameId>: every champion kill with its map position.
//! A kill's position falls inside one of the seven arenas, so the kills our team was part of
//! during a round name that round's arena (the method ArenaSweats uses on Riot's Match-V5
//! timeline). Plain local HTTPS with the client's lockfile password; nothing touches the game.

use crate::events::{Kind, Round};
use crate::live::LocalApi;
use crate::session::{read_match, write_match, MatchInfo};
use anyhow::{anyhow, Context, Result};
use log::{info, warn};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Arena centres in Map30 world units, ArenaSweats' ids 1-7 in order.
const ARENAS: [(&str, i64, i64); 7] = [
    ("Petricite Grove", 19_400, 7_400),
    ("Koi Pond", 20_900, 16_900),
    ("Frostbite Thicket", 4_200, 3_800),
    ("Ancestral Woods", 4_400, 13_900),
    ("Magma Chamber", 5_000, 19_800),
    ("Reckoner Arena", 12_300, 20_300),
    ("Desert Oasis", 15_100, 13_800),
];
/// Players stay within ~2,000 units of an arena's centre; the lobby between rounds is 4,300+ away.
const MAX_DIST: i64 = 4_000;

/// The arena a map position is in, or None outside every arena.
pub fn arena_at(x: i64, y: i64) -> Option<&'static str> {
    let (name, d) = ARENAS.iter().map(|&(n, cx, cy)| (n, (x - cx).pow(2) + (y - cy).pow(2))).min_by_key(|a| a.1)?;
    (d <= MAX_DIST * MAX_DIST).then_some(name)
}

/// League's install folder, from the Riot Client's product settings (falls back to the default).
pub fn install_dir() -> PathBuf {
    let settings = r"C:\ProgramData\Riot Games\Metadata\league_of_legends.live\league_of_legends.live.product_settings.yaml";
    std::fs::read_to_string(settings)
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| l.trim().strip_prefix("product_install_full_path:").map(|v| v.trim().trim_matches('"').replace(r"\\", r"\")))
        })
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Riot Games\League of Legends"))
}

/// League's in-game HUD scale (Config\game.cfg, [HUD] GlobalScale, 0-1), if the file says.
pub fn hud_scale() -> Option<f32> {
    parse_hud_scale(&std::fs::read_to_string(install_dir().join("Config").join("game.cfg")).ok()?)
}

fn parse_hud_scale(cfg: &str) -> Option<f32> {
    let mut hud = false;
    for l in cfg.lines().map(str::trim) {
        if l.starts_with('[') {
            hud = l.eq_ignore_ascii_case("[HUD]");
        } else if let Some(v) = l.strip_prefix("GlobalScale=").filter(|_| hud) {
            return v.trim().parse().ok();
        }
    }
    None
}

/// A client for the running League client, from its lockfile ("name:pid:port:password:protocol").
pub fn client() -> Result<LocalApi> {
    let lock = std::fs::read_to_string(install_dir().join("lockfile")).context("League client not running (no lockfile)")?;
    let parts: Vec<&str> = lock.trim().split(':').collect();
    if parts.len() < 5 {
        return Err(anyhow!("unexpected lockfile"));
    }
    LocalApi::league_client(parts[2].parse()?, parts[3])
}

/// The id of the game in progress (the client knows it while the game runs).
pub fn current_game_id() -> Option<u64> {
    client().ok()?.get("lol-gameflow/v1/session").ok()?["gameData"]["gameId"].as_u64().filter(|&id| id > 0)
}

/// The recent game created closest to `started` (within 10 minutes), from the client's match history.
pub fn find_game_id(started: SystemTime) -> Result<u64> {
    let api = client()?;
    let list = api.get("lol-match-history/v1/products/lol/current-summoner/matches?begIndex=0&endIndex=20")?;
    let at = started.duration_since(UNIX_EPOCH)?.as_millis() as i64;
    list["games"]["games"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| Some((g["gameId"].as_u64()?, (g["gameCreation"].as_i64()? - at).abs())))
        .filter(|g| g.1 < 600_000)
        .min_by_key(|g| g.1)
        .map(|g| g.0)
        .ok_or_else(|| anyhow!("no game in the match history near the recording start"))
}

/// Name each round's arena in a saved game from the client's timeline; returns how many were named.
/// Also keeps the timeline and the game summary in the folder (timeline.json, game.json).
pub fn label_arenas(folder: &Path) -> Result<usize> {
    let mut info = read_match(folder)?;
    if info.game_mode != "CHERRY" {
        return Ok(0);
    }
    let game_id = match info.game_id {
        Some(id) => id,
        None => {
            let started = std::fs::metadata(folder.join(&info.video)).and_then(|m| m.created())?;
            find_game_id(started)?
        }
    };
    let api = client()?;
    let timeline = api.get(&format!("lol-match-history/v1/game-timelines/{game_id}"))?;
    let game = api.get(&format!("lol-match-history/v1/games/{game_id}"))?;
    let named = apply_timeline(&mut info, &timeline, &game)?;
    info.game_id = Some(game_id);
    let _ = std::fs::write(folder.join("timeline.json"), serde_json::to_vec(&timeline)?);
    let _ = std::fs::write(folder.join("game.json"), serde_json::to_vec(&game)?);
    // Read again just before writing, so a change made meanwhile (a favourite) is kept.
    let mut fresh = read_match(folder)?;
    fresh.game_id = info.game_id;
    fresh.result = info.result;
    fresh.rounds = info.rounds;
    fresh.events = info.events;
    write_match(folder, &fresh)?;
    Ok(named)
}

/// Set `rounds[].arena` and the round-start labels from a timeline and the game's participants.
pub fn apply_timeline(info: &mut MatchInfo, timeline: &Value, game: &Value) -> Result<usize> {
    let (name, tag) = info.riot_id.split_once('#').unwrap_or((&info.riot_id, ""));
    let me = game["participantIdentities"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["player"]["gameName"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name)) && (tag.is_empty() || p["player"]["tagLine"].as_str().is_some_and(|t| t.eq_ignore_ascii_case(tag))))
        .and_then(|p| p["participantId"].as_i64())
        .ok_or_else(|| anyhow!("{} not in the game", info.riot_id))?;
    let parts = game["participants"].as_array().ok_or_else(|| anyhow!("no participants"))?;
    // Arena placement (1-8) from the game's result: "1st", "2nd", ... (the UI shows it as the plate).
    if let Some(place) = parts.iter().find(|p| p["participantId"].as_i64() == Some(me)).and_then(|p| p["stats"]["subteamPlacement"].as_u64()).filter(|&p| p > 0) {
        let suffix = match place { 1 => "st", 2 => "nd", 3 => "rd", _ => "th" };
        info.result = Some(format!("{place}{suffix}"));
    }
    let sub = |id: i64| parts.iter().find(|p| p["participantId"].as_i64() == Some(id)).and_then(|p| p["stats"]["playerSubteamId"].as_i64());
    let my_sub = sub(me).ok_or_else(|| anyhow!("no subteam"))?;
    let team: Vec<i64> = parts.iter().filter_map(|p| p["participantId"].as_i64()).filter(|&id| sub(id) == Some(my_sub)).collect();
    // Video time = game time + offset, from the events the game timestamped.
    let mut offs: Vec<f64> = info.events.iter().filter(|e| e.kind != Kind::GameStart).filter_map(|e| Some(e.t - e.game_time?)).collect();
    if offs.is_empty() {
        return Err(anyhow!("no game-timed events to line up the timeline"));
    }
    offs.sort_by(|a, b| a.total_cmp(b));
    let off = offs[offs.len() / 2];
    // Our team's kills (as killer, victim or assist): game seconds and arena.
    let kills: Vec<(f64, &str)> = timeline["frames"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| f["events"].as_array().into_iter().flatten())
        .filter(|e| e["type"] == "CHAMPION_KILL")
        .filter(|e| {
            let mut ids = vec![e["killerId"].as_i64(), e["victimId"].as_i64()];
            ids.extend(e["assistingParticipantIds"].as_array().into_iter().flatten().map(|v| v.as_i64()));
            ids.into_iter().flatten().any(|id| team.contains(&id))
        })
        .filter_map(|e| Some((e["timestamp"].as_f64()? / 1000.0, arena_at(e["position"]["x"].as_i64()?, e["position"]["y"].as_i64()?)?)))
        .collect();
    let mut named = 0;
    for r in info.rounds.iter_mut() {
        r.arena = if r.bye { None } else { round_arena(r, &kills, off) };
        named += r.arena.is_some() as usize;
    }
    for e in info.events.iter_mut().filter(|e| e.kind == Kind::RoundStart) {
        if let Some(r) = info.rounds.iter().find(|r| Some(r.n) == e.round) {
            e.label = match &r.arena {
                _ if r.bye => format!("Round {} · Bye", r.n),
                Some(a) => format!("Round {} · {a}", r.n),
                None => format!("Round {}", r.n),
            };
        }
    }
    Ok(named)
}

/// The arena most of our team's kills in this round happened in (2 s slack each side).
fn round_arena(r: &Round, kills: &[(f64, &str)], off: f64) -> Option<String> {
    let (a, b) = (r.start - off - 2.0, r.end - off + 2.0);
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for &(_, name) in kills.iter().filter(|k| k.0 >= a && k.0 <= b) {
        match counts.iter_mut().find(|c| c.0 == name) {
            Some(c) => c.1 += 1,
            None => counts.push((name, 1)),
        }
    }
    counts.into_iter().max_by_key(|c| c.1).map(|c| c.0.to_string())
}

/// After a game: wait for the client to have the timeline (it fetches it from Riot after the end
/// screen), then name the arenas. Retries every 20 s for up to 15 minutes in the background.
pub fn spawn_label_arenas(folder: PathBuf) {
    let _ = std::thread::Builder::new().name("nr-arenas".into()).spawn(move || {
        let until = Instant::now() + Duration::from_secs(15 * 60);
        loop {
            std::thread::sleep(Duration::from_secs(20));
            match label_arenas(&folder) {
                Ok(n) => {
                    info!("arenas named for {n} rounds from the match timeline");
                    return;
                }
                Err(e) if Instant::now() < until => log::debug!("match timeline not ready: {e}"),
                Err(e) => {
                    warn!("arena names: gave up ({e})");
                    return;
                }
            }
        }
    });
}

/// Arena games saved while the League client was closed miss their match data (placement, arena
/// names, timeline.json, game.json). While the client runs, fetch it for those from the last week.
/// `tried` keeps the folders already tried while this client runs; clear it when the client closes.
/// Games saved in the last 20 minutes are left to `spawn_label_arenas`, which is still retrying them.
pub fn catch_up(root: &Path, tried: &mut std::collections::HashSet<PathBuf>) {
    let now = std::time::SystemTime::now();
    let age = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|m| now.duration_since(m).ok());
    for e in crate::library::list(root) {
        let f = e.folder;
        if e.info.game_mode != "CHERRY" || f.join("game.json").exists() || tried.contains(&f) {
            continue;
        }
        let Some(a) = age(&f.join("match.json")) else { continue };
        if a < Duration::from_secs(20 * 60) || a > Duration::from_secs(7 * 24 * 3600) {
            continue;
        }
        tried.insert(f.clone());
        match label_arenas(&f) {
            Ok(n) => info!("match data fetched later for {} ({n} arenas named)", f.display()),
            Err(e) => log::debug!("match data for {}: {e}", f.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_scale_from_game_cfg() {
        let cfg = "[General]\nGlobalScale=0.9\n[HUD]\nShowTimestamps=0\nGlobalScale=0.2100\n[Chat]\n";
        assert_eq!(parse_hud_scale(cfg), Some(0.21));
        assert_eq!(parse_hud_scale("[HUD]\nFlipMiniMap=0\n"), None);
    }

    #[test]
    fn arena_centres() {
        assert_eq!(arena_at(20_524, 16_674), Some("Koi Pond"));
        assert_eq!(arena_at(16_405, 14_455), Some("Desert Oasis"));
        assert_eq!(arena_at(10_000, 10_000), None);
        assert_eq!(crate::util::base64(b"riot:pw"), "cmlvdDpwdw==");
        assert_eq!(crate::util::base64(b"ab"), "YWI=");
    }
}

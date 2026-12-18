//! ArenaSweats Desktop's stream overlay (the OBS browser source at http://127.0.0.1:18763/overlay).
//! While a game records, its state is read once a second (GET only, like the OBS source does) and
//! every change is saved to `overlay.jsonl` beside the video, so replays can show the overlay as it
//! was. The overlay's own page files are cached once so replays work without ArenaSweats running.

use crate::live::LocalApi;
use crate::util::now_hns;
use log::{info, warn};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

pub const PORT: u16 = 18763;
pub const LOG_FILE: &str = "overlay.jsonl";

/// The overlay page's files, then its badge and rank pictures (kept out of the binary's plain text).
fn files() -> Vec<String> {
    let list = crate::hidden!("overlay.html|stream.css|stream.js|layout.js|messages.js|i18n.js|arenasweats-logo.png|assets/Montserrat-Bold.ttf|assets/Montserrat-Regular.ttf|assets/corner.png|assets/side-edge.png|assets/top-edge.png");
    let badges = crate::hidden!("pr|ot|tt|tht|vr|fb|ae|ag-ch|ag-gm|ag-m|ag-d|ag-e|ag-p|ag-g|ag-s|ag-b|ag-i");
    let ranks = crate::hidden!("unranked|iron|bronze|silver|gold|platinum|emerald|diamond|master|grandmaster|challenger");
    let pre = (crate::hidden!("assets/badge-"), crate::hidden!("assets/rank-"));
    let mut v: Vec<String> = list.split('|').map(String::from).collect();
    v.extend(badges.split('|').map(|b| format!("{}{b}.png", pre.0)));
    v.extend(ranks.split('|').map(|d| format!("{}{d}.png", pre.1)));
    v
}

/// Saves the overlay page files into `dir`; only files not there yet are fetched.
pub fn cache_assets(api: &LocalApi, dir: &Path) {
    let names = files();
    let missing: Vec<&String> = names.iter().filter(|n| !dir.join(n.as_str()).exists()).collect();
    if missing.is_empty() {
        return;
    }
    let mut saved = 0;
    for n in missing {
        match api.get_raw(n) {
            Ok(body) => {
                let p = dir.join(n.as_str());
                let tmp = p.with_extension("part");
                let _ = std::fs::create_dir_all(p.parent().unwrap());
                if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, &p).is_ok() {
                    saved += 1;
                }
            }
            Err(e) => warn!("overlay file {n}: {e}"),
        }
    }
    if saved > 0 {
        info!("cached {saved} overlay files in {}", dir.display());
    }
}

/// The saved overlay states of a match, in time order: (seconds into the video, state JSON).
pub fn load_states(folder: &Path) -> Vec<(f64, String)> {
    let Ok(text) = std::fs::read_to_string(folder.join(LOG_FILE)) else { return Vec::new() };
    let mut v: Vec<(f64, String)> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|j| Some((j["t"].as_f64()?, j.get("state")?.to_string())))
        .collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let rounds: Vec<RoundSpan> = std::fs::read(folder.join("match.json"))
        .ok()
        .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
        .and_then(|m| {
            m["rounds"].as_array().map(|r| {
                r.iter()
                    .filter_map(|r| {
                        let vs = r["vs"].as_array().map(|v| v.iter().filter_map(|c| c.as_str().map(String::from)).collect()).unwrap_or_default();
                        Some(RoundSpan { start: r["start"].as_f64()?, end: r["end"].as_f64()?, vs })
                    })
                    .collect()
            })
        })
        .unwrap_or_default();
    round_boxes(v, &rounds)
}

/// A round of the match (match.json): video seconds and the opponents' champions when known.
pub struct RoundSpan {
    pub start: f64,
    pub end: f64,
    pub vs: Vec<String>,
}

/// How long before a round's start a Tab read is taken as that round's players when the round's
/// opponents aren't known. Early in the shop Tab still shows the last round's players; the next
/// round's show from when its matchup is revealed (seen 1-15 s before the fight phase).
const PRE_ROUND: f64 = 20.0;

/// Replays show a round's players (the side boxes) for the whole round. Desktop only reads them
/// while Tab is held, so one read of the round is shown from the round's start to its end: the
/// first one, since the last round ended, that has all the round's opponents; else the first one
/// from 20 s before the start. The page shows round boxes only with `tab` on, so outside Tab it
/// gets `tab` on with the rating projection turned off (that still shows only while Tab was held).
fn round_boxes(states: Vec<(f64, String)>, rounds: &[RoundSpan]) -> Vec<(f64, String)> {
    use serde_json::Value;
    let parsed: Vec<(f64, Value)> = states.iter().filter_map(|s| Some((s.0, serde_json::from_str(&s.1).ok()?))).collect();
    if parsed.is_empty() || rounds.is_empty() {
        return states;
    }
    let has_players = |v: &Value| v["roundPlayers"].as_array().is_some_and(|p| !p.is_empty());
    let key = |c: &str| c.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
    let has_all = |v: &Value, vs: &[String]| {
        let champs: Vec<String> = v["roundPlayers"].as_array().into_iter().flatten().filter_map(|p| p["champion"].as_str().map(key)).collect();
        vs.iter().all(|c| champs.contains(&key(c)))
    };
    let players: Vec<Option<&Value>> = rounds
        .iter()
        .enumerate()
        .map(|(k, r)| {
            let since = if k == 0 { f64::MIN } else { rounds[k - 1].end };
            let pick = if r.vs.is_empty() {
                parsed.iter().find(|(t, v)| *t >= since.max(r.start - PRE_ROUND) && *t < r.end && has_players(v))
            } else {
                parsed.iter().find(|(t, v)| *t >= since && *t < r.end && has_players(v) && has_all(v, &r.vs))
            };
            pick.map(|(_, v)| &v["roundPlayers"])
        })
        .collect();
    let mut times: Vec<f64> = parsed.iter().map(|s| s.0).chain(rounds.iter().flat_map(|r| [r.start, r.end])).collect();
    times.sort_by(f64::total_cmp);
    times.dedup();
    let mut out: Vec<(f64, String)> = Vec::new();
    for t in times {
        let i = parsed.partition_point(|s| s.0 <= t);
        let Some((_, base)) = i.checked_sub(1).and_then(|i| parsed.get(i)) else { continue };
        let mut s = base.clone();
        let round = rounds.iter().position(|r| t >= r.start && t < r.end);
        if let Some(p) = round.and_then(|r| players[r]) {
            if s["active"] == Value::Bool(true) {
                if !has_players(&s) {
                    s["roundPlayers"] = p.clone();
                }
                if s["tab"] != Value::Bool(true) {
                    s["tab"] = Value::Bool(true);
                    s["settings"]["projections"] = Value::Bool(false);
                }
            }
        }
        let text = s.to_string();
        if out.last().map(|o| o.1 != text).unwrap_or(true) {
            out.push((t, text));
        }
    }
    out
}

/// The state shown at `t`: the last change at or before it (the first one before any change).
pub fn state_at(states: &[(f64, String)], t: f64) -> Option<&str> {
    let i = states.partition_point(|s| s.0 <= t);
    states.get(i.saturating_sub(1)).map(|s| s.1.as_str())
}

/// Records the overlay state until `stop` is set. `start_hns` is the video's time zero (QPC).
pub fn record(folder: PathBuf, cache_dir: PathBuf, stats: Arc<crate::recorder::Stats>, stop: Arc<AtomicBool>) {
    let Ok(api) = LocalApi::local_http(PORT) else { return };
    let mut last = Vec::new();
    let mut cached = false;
    let mut fails = 0u32;
    while !stop.load(SeqCst) {
        std::thread::sleep(Duration::from_secs(1));
        if stop.load(SeqCst) {
            break;
        }
        let t0 = stats.start_hns.load(SeqCst);
        if t0 == 0 {
            continue;
        }
        // `rounds=1` asks Desktop for this round's players while Tab is held, as the OBS source does.
        let body = match api.get_raw(&crate::hidden!("state?rounds=1")) {
            Ok(b) => b,
            Err(_) => {
                fails += 1;
                // Not running: check again less often.
                if fails > 5 {
                    std::thread::sleep(Duration::from_secs(9));
                }
                continue;
            }
        };
        fails = 0;
        if !cached {
            cache_assets(&api, &cache_dir);
            cached = true;
        }
        if body == last {
            continue;
        }
        let Ok(state) = serde_json::from_slice::<serde_json::Value>(&body) else { continue };
        last = body;
        let t = (now_hns() - t0) as f64 / 1e7;
        // Opened per line: Windows can't rename the match folder while a file in it is open.
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(folder.join(LOG_FILE)) {
            let line = serde_json::json!({ "t": (t * 10.0).round() / 10.0, "state": state });
            let _ = writeln!(f, "{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn round_boxes_stay_up_all_round() {
        let st = |active: bool, tab: bool, players: Value| json!({"active": active, "tab": tab, "roundPlayers": players, "settings": {"projections": true, "rounds": true}}).to_string();
        let p = json!([{"champion": "Ahri", "side": 1}]);
        let states = vec![(0.0, st(false, false, json!([]))), (10.0, st(true, false, json!([]))), (25.0, st(true, true, p.clone())), (26.0, st(true, false, json!([])))];
        let out = round_boxes(states, &[RoundSpan { start: 20.0, end: 40.0, vs: Vec::new() }]);
        let at = |t: f64| -> Value { serde_json::from_str(state_at(&out, t).unwrap()).unwrap() };
        // Before the round: as recorded.
        assert_eq!(at(15.0)["tab"], json!(false));
        // From the round's start, before Tab was pressed: boxes on, projection off.
        assert_eq!(at(20.0)["roundPlayers"], p);
        assert_eq!(at(20.0)["tab"], json!(true));
        assert_eq!(at(20.0)["settings"]["projections"], json!(false));
        // While Tab was held: the projection too.
        assert_eq!(at(25.5)["settings"]["projections"], json!(true));
        // After Tab, still in the round: boxes stay, projection goes.
        assert_eq!(at(30.0)["roundPlayers"], p);
        assert_eq!(at(30.0)["settings"]["projections"], json!(false));
        // After the round: as recorded.
        assert_eq!(at(41.0)["tab"], json!(false));
        assert_eq!(at(41.0)["roundPlayers"], json!([]));
    }

    #[test]
    fn hidden_file_names() {
        let f = files();
        assert_eq!(f.len(), 12 + 17 + 11);
        assert_eq!(f[2], "stream.js");
        assert!(f.contains(&"assets/badge-ag-ch.png".to_string()) && f.contains(&"assets/rank-challenger.png".to_string()));
        assert_eq!(crate::hidden!("state?rounds=1"), "state?rounds=1");
    }

    #[test]
    fn round_boxes_match_the_opponents() {
        let st = |players: Value| json!({"active": true, "tab": !players.as_array().unwrap().is_empty(), "roundPlayers": players, "settings": {"projections": true}}).to_string();
        let old = json!([{"champion": "Garen"}, {"champion": "Rengar"}]);
        let new = json!([{"champion": "Rek'Sai"}, {"champion": "Rengar"}]);
        // In the shop: last round's players first, then this round's; nothing read in the round.
        let states = vec![(0.0, st(json!([]))), (50.0, st(old)), (51.0, st(json!([]))), (90.0, st(new.clone())), (91.0, st(json!([])))];
        let rounds = [RoundSpan { start: 10.0, end: 40.0, vs: vec!["Garen".into()] }, RoundSpan { start: 100.0, end: 140.0, vs: vec!["RekSai".into()] }];
        let out = round_boxes(states, &rounds);
        let at = |t: f64| -> Value { serde_json::from_str(state_at(&out, t).unwrap()).unwrap() };
        assert_eq!(at(120.0)["roundPlayers"], new);
    }
}

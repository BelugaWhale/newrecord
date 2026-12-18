//! Turns Live Client events into the match timeline: kills, deaths, assists, multikills, objectives,
//! the result, and (in Arena) rounds.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    GameStart,
    RoundStart,
    RoundEnd,
    Kill,
    Death,
    Assist,
    Multikill,
    Ultimate,
    /// Lived through a fight at very low health, or got a kill while nearly dead (closecall.rs).
    CloseCall,
    Flash,
    FirstBlood,
    Ace,
    Dragon,
    Herald,
    Baron,
    Turret,
    Inhibitor,
    Victory,
    Defeat,
    Bookmark,
}

impl Kind {
    /// Seconds before / after the moment that a clip of this event covers (Outplayed's defaults).
    pub fn window(self) -> (f64, f64) {
        match self {
            Kind::Kill | Kind::Assist | Kind::Multikill | Kind::FirstBlood => (12.0, 8.0),
            Kind::Death => (12.0, 3.0),
            Kind::Ultimate | Kind::Flash => (5.0, 5.0),
            Kind::CloseCall => (12.0, 6.0),
            Kind::Victory | Kind::Defeat => (10.0, 1.0),
            Kind::Bookmark => (20.0, 0.0),
            _ => (10.0, 5.0),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Event {
    pub kind: Kind,
    /// Seconds from the start of the video.
    pub t: f64,
    /// Seconds of game time, when the event came from the game.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_time: Option<f64>,
    pub label: String,
    /// Riot's EventID (deduplication).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Round {
    pub n: u32,
    pub start: f64,
    pub end: f64,
    /// True when the start was estimated from the first fight rather than seen on screen.
    pub start_estimated: bool,
    pub vs: Vec<String>,
    /// "W" or "L" when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Arena name, from the League client's match timeline after the game (lcu.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arena: Option<String>,
    /// A bye: our team skipped combat this round (we only watched another fight).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bye: bool,
}

#[derive(Clone, Debug, Default)]
struct Player {
    names: Vec<String>,
    champion: String,
    team: String,
}

fn norm(s: &str) -> String {
    s.split('#').next().unwrap_or("").trim().to_lowercase()
}

#[derive(Clone, Debug)]
struct RawKill {
    game_time: f64,
    killer: Option<usize>,
    victim: Option<usize>,
    assisters: Vec<usize>,
}

/// Collects game events during a match. Times are converted to video seconds by the caller's clock.
#[derive(Default)]
pub struct Tracker {
    pub mode: String,
    pub riot_id: String,
    pub champion: String,
    players: Vec<Player>,
    me: Option<usize>,
    seen: HashSet<i64>,
    pub events: Vec<Event>,
    kills: Vec<RawKill>,
    pub result: Option<String>,
    pub next_event_id: i64,
}

impl Tracker {
    pub fn is_arena(&self) -> bool {
        self.mode.eq_ignore_ascii_case("CHERRY")
    }

    /// Our player's index in the /playerlist given to `set_players`.
    pub fn me(&self) -> Option<usize> {
        self.me
    }

    /// `active_name`: /activeplayername; `players`: /playerlist.
    pub fn set_players(&mut self, active_name: &str, players: &Value) {
        let Some(list) = players.as_array() else { return };
        self.riot_id = active_name.to_string();
        let me_norm = norm(active_name);
        self.players.clear();
        for p in list {
            let mut names = Vec::new();
            for k in ["riotIdGameName", "riotId", "summonerName"] {
                if let Some(s) = p[k].as_str() {
                    let n = norm(s);
                    if !n.is_empty() && !names.contains(&n) {
                        names.push(n);
                    }
                }
            }
            self.players.push(Player { names, champion: p["championName"].as_str().unwrap_or("").to_string(), team: p["team"].as_str().unwrap_or("").to_string() });
        }
        // Champion names are aliases too (Arena and streamer mode can show champions instead of names).
        let champs: Vec<String> = self.players.iter().map(|p| norm(&p.champion)).collect();
        for (i, c) in champs.iter().enumerate() {
            let unique = champs.iter().filter(|x| *x == c).count() == 1;
            let clash = self.players.iter().enumerate().any(|(j, p)| j != i && p.names.contains(c));
            if unique && !clash && !c.is_empty() && !self.players[i].names.contains(c) {
                self.players[i].names.push(c.clone());
            }
        }
        self.me = self.players.iter().position(|p| p.names.contains(&me_norm));
        if let Some(i) = self.me {
            self.champion = self.players[i].champion.clone();
        }
    }

    fn who(&self, name: &str) -> Option<usize> {
        let n = norm(name);
        if n.is_empty() {
            return None;
        }
        self.players.iter().position(|p| p.names.contains(&n))
    }

    fn champ(&self, i: Option<usize>, fallback: &str) -> String {
        i.map(|i| self.players[i].champion.clone()).filter(|c| !c.is_empty()).unwrap_or_else(|| fallback.to_string())
    }

    fn my_team(&self) -> Option<&str> {
        self.me.map(|i| self.players[i].team.as_str()).filter(|t| !t.is_empty())
    }

    fn on_my_team(&self, name: &str) -> bool {
        match (self.who(name), self.my_team()) {
            (Some(i), Some(t)) => self.players[i].team == t && !self.is_arena(),
            _ => false,
        }
    }

    /// Adds new events from /eventdata. `to_video` converts game seconds to video seconds.
    pub fn ingest(&mut self, eventdata: &Value, to_video: impl Fn(f64) -> f64) {
        let list = eventdata["Events"].as_array().or_else(|| eventdata.as_array());
        let Some(list) = list else { return };
        for e in list {
            let Some(id) = e["EventID"].as_i64() else { continue };
            if !self.seen.insert(id) {
                continue;
            }
            self.next_event_id = self.next_event_id.max(id + 1);
            let gt = e["EventTime"].as_f64().unwrap_or(0.0);
            let t = to_video(gt);
            let name = e["EventName"].as_str().unwrap_or("");
            let s = |k: &str| e[k].as_str().unwrap_or("").to_string();
            let mut found: Vec<(Kind, String)> = Vec::new();
            let mut push = |kind: Kind, label: String| found.push((kind, label));
            match name {
                "GameStart" => push(Kind::GameStart, "Game start".into()),
                "ChampionKill" => {
                    let killer = self.who(&s("KillerName"));
                    let victim = self.who(&s("VictimName"));
                    let assisters: Vec<usize> = e["Assisters"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).filter_map(|x| self.who(x)).collect()).unwrap_or_default();
                    let victim_champ = self.champ(victim, &s("VictimName"));
                    let killer_champ = self.champ(killer, &s("KillerName"));
                    if self.me.is_some() && killer == self.me {
                        push(Kind::Kill, format!("Killed {victim_champ}"));
                    } else if self.me.is_some() && victim == self.me {
                        push(Kind::Death, format!("Killed by {killer_champ}"));
                    } else if self.me.is_some() && assisters.contains(&self.me.unwrap()) {
                        push(Kind::Assist, format!("Assist on {victim_champ}"));
                    }
                    self.kills.push(RawKill { game_time: gt, killer, victim, assisters });
                }
                "Multikill" => {
                    if self.who(&s("KillerName")) == self.me && self.me.is_some() {
                        let label = match e["KillStreak"].as_i64().unwrap_or(2) {
                            2 => "Double kill",
                            3 => "Triple kill",
                            4 => "Quadra kill",
                            _ => "Penta kill",
                        };
                        push(Kind::Multikill, label.into());
                    }
                }
                "FirstBlood" => {
                    if self.who(&s("Recipient")) == self.me && self.me.is_some() {
                        push(Kind::FirstBlood, "First blood".into());
                    }
                }
                "Ace" => {
                    // Arena has six teams but Live Client names only ORDER/CHAOS, so an Ace can't be
                    // told apart from other teams' (and the rounds already show who went out).
                    if !self.is_arena() && self.my_team().map(|t| t.eq_ignore_ascii_case(&s("AcingTeam"))).unwrap_or(false) {
                        push(Kind::Ace, "Ace".into());
                    }
                }
                "DragonKill" | "HeraldKill" | "BaronKill" => {
                    let killer = s("KillerName");
                    let mine = self.on_my_team(&killer);
                    let kind = match name {
                        "DragonKill" => Kind::Dragon,
                        "HeraldKill" => Kind::Herald,
                        _ => Kind::Baron,
                    };
                    let what = match kind {
                        Kind::Dragon => format!("{} dragon", s("DragonType")),
                        Kind::Herald => "Rift Herald".into(),
                        _ => "Baron Nashor".into(),
                    };
                    let stolen = if s("Stolen") == "True" { " (stolen)" } else { "" };
                    push(kind, format!("{}{} {what}{stolen}", if mine { "We took" } else { "Enemy took" }, ""));
                }
                "TurretKilled" | "InhibKilled" => {
                    let obj = if name == "TurretKilled" { s("TurretKilled") } else { s("InhibKilled") };
                    // Names look like Turret_T2_L_03_A: T1 is ORDER's structure, T2 is CHAOS's.
                    let owner = if obj.contains("_T1_") { "ORDER" } else if obj.contains("_T2_") { "CHAOS" } else { "" };
                    let ours = self.my_team().map(|t| !owner.is_empty() && !t.eq_ignore_ascii_case(owner)).unwrap_or(false);
                    let kind = if name == "TurretKilled" { Kind::Turret } else { Kind::Inhibitor };
                    let what = if kind == Kind::Turret { "turret" } else { "inhibitor" };
                    push(kind, if ours { format!("Destroyed a {what}") } else { format!("Lost a {what}") });
                }
                "GameEnd" => {
                    let win = s("Result").eq_ignore_ascii_case("Win");
                    self.result = Some(if win { "Win" } else { "Lose" }.into());
                    push(if win { Kind::Victory } else { Kind::Defeat }, if win { "Victory".into() } else { "Defeat".into() });
                }
                _ => {}
            }
            for (kind, label) in found {
                self.events.push(Event { kind, t, game_time: Some(gt), label, id: Some(id), round: None });
            }
        }
    }

    pub fn add_event(&mut self, kind: Kind, t: f64, label: &str) {
        self.events.push(Event { kind, t, game_time: None, label: label.into(), id: None, round: None });
    }

    pub fn kda(&self) -> (u32, u32, u32) {
        let c = |k: Kind| self.events.iter().filter(|e| e.kind == k).count() as u32;
        (c(Kind::Kill), c(Kind::Death), c(Kind::Assist))
    }

    /// The Arena partner: the player who most often shares fights with us.
    /// Players who share our kills (Arena teams are 3: up to 2 teammates).
    fn teammate_indices(&self) -> Vec<usize> {
        let Some(me) = self.me else { return Vec::new() };
        let mut score: HashMap<usize, u32> = HashMap::new();
        for k in &self.kills {
            let mut involved: Vec<usize> = k.assisters.clone();
            involved.extend(k.killer);
            if involved.contains(&me) {
                for p in involved.iter().filter(|&&p| p != me) {
                    *score.entry(*p).or_default() += 1;
                }
            }
        }
        let mut v: Vec<(usize, u32)> = score.into_iter().filter(|x| x.1 >= 2).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v.into_iter().take(2).map(|x| x.0).collect()
    }

    pub fn teammates(&self) -> Vec<String> {
        self.teammate_indices().into_iter().map(|i| self.players[i].champion.clone()).collect()
    }

    pub fn partner(&self) -> Option<String> {
        self.teammates().into_iter().next()
    }

    /// Arena rounds from the fights we were in: kills close together form one round, which ends at
    /// its last kill. Rounds are later refined with the on-screen round start when available.
    /// Arena rounds from the fight phases seen on screen (video seconds). A round ends at its last
    /// kill involving our team or its opponents (+3 s), or when the fight phase ends.
    pub fn arena_rounds_seen(&self, fights: &[(f64, f64)], to_video: impl Fn(f64) -> f64) -> Vec<Round> {
        let Some(me) = self.me else { return Vec::new() };
        let mates = self.teammate_indices();
        let ours = |i: usize| i == me || mates.contains(&i);
        let mut rounds = Vec::new();
        for (n, &(s, e)) in fights.iter().enumerate() {
            let inside: Vec<&RawKill> = self
                .kills
                .iter()
                .filter(|k| {
                    let t = to_video(k.game_time);
                    t >= s && t <= e && (k.killer.map(ours).unwrap_or(false) || k.victim.map(ours).unwrap_or(false) || k.assisters.iter().any(|&a| ours(a)))
                })
                .collect();
            let end = inside.last().map(|k| (to_video(k.game_time) + 3.0).min(e)).unwrap_or(e);
            let (vs, result) = self.summarize(&inside, ours, mates.len());
            // No kill involving our team in a whole fight: a bye (a fight always ends with a team out).
            let bye = inside.is_empty();
            rounds.push(Round { n: n as u32 + 1, start: s, end, start_estimated: false, vs, result, arena: None, bye });
        }
        rounds
    }

    fn summarize(&self, kills: &[&RawKill], ours: impl Fn(usize) -> bool, mates: usize) -> (Vec<String>, Option<String>) {
        let mut vs: Vec<String> = Vec::new();
        let mut our_deaths = 0;
        let mut their_deaths = 0;
        for k in kills {
            for i in k.killer.into_iter().chain(k.victim).chain(k.assisters.iter().copied()) {
                if !ours(i) {
                    let c = self.players[i].champion.clone();
                    if !vs.contains(&c) {
                        vs.push(c);
                    }
                }
            }
            match k.victim {
                Some(v) if ours(v) => our_deaths += 1,
                Some(_) => their_deaths += 1,
                None => {}
            }
        }
        // Team size is ours (1 + teammates found); a team is out when all of it has died.
        let need = 1 + mates;
        let result = if our_deaths >= need && their_deaths < need {
            Some("L".into())
        } else if their_deaths >= need || (their_deaths > 0 && our_deaths == 0) {
            Some("W".into())
        } else {
            None
        };
        (vs, result)
    }

    pub fn arena_rounds(&self, to_video: impl Fn(f64) -> f64) -> Vec<Round> {
        let Some(me) = self.me else { return Vec::new() };
        let mates = self.teammate_indices();
        let ours = |i: usize| i == me || mates.contains(&i);
        let relevant: Vec<&RawKill> = self
            .kills
            .iter()
            .filter(|k| k.killer.map(ours).unwrap_or(false) || k.victim.map(ours).unwrap_or(false) || k.assisters.iter().any(|&a| ours(a)))
            .collect();
        let mut rounds: Vec<Round> = Vec::new();
        let mut cluster: Vec<&RawKill> = Vec::new();
        let flush = |cluster: &mut Vec<&RawKill>, rounds: &mut Vec<Round>| {
            if cluster.is_empty() {
                return;
            }
            let first = cluster[0].game_time;
            let last = cluster[cluster.len() - 1].game_time;
            let prev_end = rounds.last().map(|r| r.end).unwrap_or(0.0);
            let start = (to_video(first) - 20.0).max(prev_end + 5.0).max(0.0);
            let (vs, result) = self.summarize(cluster, ours, mates.len());
            rounds.push(Round { n: rounds.len() as u32 + 1, start, end: to_video(last) + 1.0, start_estimated: true, vs, result, arena: None, bye: false });
            cluster.clear();
        };
        for k in relevant {
            if let Some(prev) = cluster.last() {
                if k.game_time - prev.game_time > 25.0 {
                    flush(&mut cluster, &mut rounds);
                }
            }
            cluster.push(k);
        }
        flush(&mut cluster, &mut rounds);
        rounds
    }

    /// Tags each event with the round it falls in.
    pub fn assign_rounds(events: &mut [Event], rounds: &[Round]) {
        for e in events.iter_mut() {
            e.round = rounds.iter().find(|r| e.t >= r.start - 0.5 && e.t <= r.end + 0.5).map(|r| r.n);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kills_deaths_assists_and_rounds() {
        let mut t = Tracker { mode: "CHERRY".into(), ..Default::default() };
        let players = json!([
            {"riotIdGameName": "Me", "riotId": "Me#OCE", "championName": "Yasuo", "team": "ORDER"},
            {"riotIdGameName": "Pal", "riotId": "Pal#OCE", "championName": "Lulu", "team": "ORDER"},
            {"riotIdGameName": "A", "championName": "Garen", "team": "ORDER"},
            {"riotIdGameName": "B", "championName": "Ashe", "team": "ORDER"}
        ]);
        t.set_players("Me#OCE", &players);
        let ev = json!({"Events": [
            {"EventID": 0, "EventName": "GameStart", "EventTime": 0.0},
            {"EventID": 1, "EventName": "ChampionKill", "EventTime": 100.0, "KillerName": "Me", "VictimName": "B", "Assisters": ["Pal"]},
            {"EventID": 2, "EventName": "ChampionKill", "EventTime": 110.0, "KillerName": "Pal", "VictimName": "A", "Assisters": ["Me"]},
            {"EventID": 2, "EventName": "ChampionKill", "EventTime": 110.0, "KillerName": "Pal", "VictimName": "A", "Assisters": ["Me"]},
            {"EventID": 3, "EventName": "ChampionKill", "EventTime": 200.0, "KillerName": "Garen", "VictimName": "Yasuo", "Assisters": []},
            {"EventID": 4, "EventName": "ChampionKill", "EventTime": 205.0, "KillerName": "Ashe", "VictimName": "Pal", "Assisters": ["A"]},
            {"EventID": 5, "EventName": "GameEnd", "EventTime": 300.0, "Result": "Win"}
        ]});
        t.ingest(&ev, |g| g - 10.0);
        assert_eq!(t.kda(), (1, 1, 1));
        assert_eq!(t.result.as_deref(), Some("Win"));
        assert_eq!(t.teammates(), vec!["Lulu".to_string()]);
        let r = t.arena_rounds(|g| g - 10.0);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].result.as_deref(), Some("W"));
        assert_eq!(r[1].result.as_deref(), Some("L"));
        assert!((r[0].end - 101.0).abs() < 1e-6);
    }
}

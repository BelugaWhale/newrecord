//! Flash casts, from the summoner spell icons (D and F, right of R). When Flash is cast, its icon
//! changes at once: in Arena it turns into a grey hourglass until Flash is back; with charges (an
//! augment) it fills blue for 1 s while charges are left, and with a long timer after the last;
//! elsewhere it fills with the blue cooldown, as R's does. The same tracker finds these moments
//! (crate::ult::CooldownTracker); each is given to the press of Flash's key just before it (Flash
//! has no cast time) and the marker goes at the press: without a press, no marker. Which key holds
//! Flash, and its name, come from the Live Client API (the player's summonerSpells).

use crate::tap::{Measure, Samples};
use crate::ult::{Cast, CastMatcher, CooldownTracker, Look, ReadyRuns, FILL};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The summoner spell keys, D and F (virtual-key codes): key 0 and key 1 here.
pub const KEYS: [u32; 2] = [0x44, 0x46];
/// Flash shows its cooldown within this of the press (QPC 100 ns).
const DELAY: i64 = 10_000_000;

/// Arena's Flash after use: a grey hourglass, about half of the tapped area dark grey (0.45-0.6).
/// Before it, Flash's art (or its red cross while Flash is disabled) is colourful (52-81) and has
/// almost no grey. A dimmed or tinted icon (a black screen, Jhin's ultimate, the arena's colour
/// washes) is neither: it reads as in between, so the hourglass coming back after it is no cast.
fn hourglass(m: &Measure) -> f32 {
    if m.neutral < 0.3 && m.colour < 45.0 {
        0.35
    } else {
        m.neutral
    }
}

/// The hourglass replaces the art from one frame to the next (a dimmed icon fading back takes
/// longer) and holds; no long hold, so a lone grey frame before a dimmed icon is nothing.
pub const HOURGLASS: Look = Look { value: hourglass, low: 0.3, high: 0.45, hold_min: 0.4, full: 0.9, high_long: f32::MAX, rise: 5_000_000, hold: 4_000_000 };

/// Flash's blue fill: as R's, but at once and held only 0.2 s (a charge's 1 s lockout counts; blue
/// screen flashes last up to 0.17 s).
pub const FLASH_FILL: Look = Look { rise: 5_000_000, hold: 2_000_000, ..FILL };

/// One D or F press, and whether it cast Flash (saved to check the detector with `nrec ult-replay`).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SpellCheck {
    /// "D" or "F".
    pub key: String,
    /// Video seconds.
    pub t: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flash: bool,
}

/// Which key (0 = D, 1 = F) holds Flash, and its name, from a Live Client API player entry.
pub fn flash_slot(player: &Value) -> Option<(usize, String)> {
    ["summonerSpellOne", "summonerSpellTwo"].iter().enumerate().find_map(|(i, k)| {
        let s = &player["summonerSpells"][*k];
        let raw = s["rawDisplayName"].as_str().unwrap_or("");
        let name = s["displayName"].as_str().unwrap_or("");
        // rawDisplayName is the same in every language (SummonerFlash; SummonerCherryFlash in Arena).
        (raw.contains("Flash") || name == "Flash").then(|| (i, if name.is_empty() { "Flash".to_string() } else { name.to_string() }))
    })
}

/// Watches Flash's icon during a game.
pub struct FlashWatch {
    /// Flash's key and name, once known.
    slot: Option<(usize, String)>,
    /// The icon's blue fill and its hourglass.
    trackers: [CooldownTracker; 2],
    matcher: CastMatcher,
    /// Every D and F press (key, QPC time), and the Flash casts found (press, cooldown start).
    presses: Vec<(usize, i64)>,
    casts: Vec<(i64, i64)>,
}

impl Default for FlashWatch {
    fn default() -> Self {
        Self { slot: None, trackers: [CooldownTracker::new(FLASH_FILL), CooldownTracker::new(HOURGLASS)], matcher: CastMatcher::with_max_delay(DELAY), presses: Vec::new(), casts: Vec::new() }
    }
}

impl FlashWatch {
    /// Learns Flash's key from the player's Live Client API entry (/playerlist).
    pub fn set_player(&mut self, player: &Value) {
        if self.slot.is_none() {
            self.slot = flash_slot(player);
            if let Some((k, name)) = &self.slot {
                log::info!("{name} on {}", if *k == 0 { "D" } else { "F" });
            }
        }
    }

    pub fn label(&self) -> &str {
        self.slot.as_ref().map(|s| s.1.as_str()).unwrap_or("Flash")
    }

    /// Takes new D/F presses and the D and F icon taps; returns new Flash casts (press, cooldown start).
    pub fn step(&mut self, new: impl IntoIterator<Item = (usize, i64)>, taps: &[Samples]) -> Vec<(i64, i64)> {
        self.presses.extend(new);
        let Some((slot, _)) = self.slot else { return Vec::new() };
        let Some(tap) = taps.get(slot) else { return Vec::new() };
        let keys: Vec<i64> = self.presses.iter().filter(|p| p.0 == slot).map(|p| p.1).collect();
        let fresh = tap.since(self.trackers[0].last_t());
        let mut starts: Vec<i64> = self.trackers.iter_mut().flat_map(|k| k.feed(&fresh)).collect();
        starts.sort();
        let mut out = Vec::new();
        for start in starts {
            match self.matcher.cast(&keys, start, &ReadyRuns::default()) {
                Cast::Press(p) => out.push((p, start)),
                other => log::info!("{} cooldown: {other:?}", self.label()),
            }
        }
        self.casts.extend(&out);
        out
    }

    /// Takes the last presses and gives every D and F press with its verdict, in video seconds.
    pub fn checks(&mut self, new: impl IntoIterator<Item = (usize, i64)>, secs: impl Fn(i64) -> f64) -> Vec<SpellCheck> {
        self.presses.extend(new);
        self.presses.iter().map(|&(k, t)| SpellCheck { key: if k == 0 { "D" } else { "F" }.into(), t: secs(t), flash: self.casts.iter().any(|c| c.0 == t) }).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flash_key_from_the_api() {
        let p: Value = serde_json::json!({"summonerSpells": {
            "summonerSpellOne": {"displayName": "Flash", "rawDisplayName": "GeneratedTip_SummonerSpell_SummonerCherryFlash_DisplayName"},
            "summonerSpellTwo": {"displayName": "Flee", "rawDisplayName": "GeneratedTip_SummonerSpell_SummonerCherryHold_DisplayName"}}});
        assert_eq!(flash_slot(&p), Some((0, "Flash".into())));
        let p: Value = serde_json::json!({"summonerSpells": {
            "summonerSpellOne": {"displayName": "Ignite", "rawDisplayName": "GeneratedTip_SummonerSpell_SummonerDot_DisplayName"},
            "summonerSpellTwo": {"displayName": "Blitz", "rawDisplayName": "GeneratedTip_SummonerSpell_SummonerFlash_DisplayName"}}});
        assert_eq!(flash_slot(&p), Some((1, "Blitz".into())));
        assert_eq!(flash_slot(&serde_json::json!({})), None);
    }

    #[test]
    fn arena_flash_turns_into_an_hourglass() {
        // 30 Hz: Flash ready (art, no grey) for 3 s, D pressed, the hourglass from 0.05 s later.
        let mut w = FlashWatch::default();
        w.set_player(&serde_json::json!({"summonerSpells": {"summonerSpellOne": {"displayName": "Flash", "rawDisplayName": "SummonerCherryFlash"}}}));
        let taps: [Samples; 2] = Default::default();
        for k in 1..300 {
            let (neutral, colour) = if k < 92 { (0.02, 80.0) } else { (0.55, 3.0) };
            taps[0].push(k * 333_333, Measure { neutral, colour, ..Default::default() });
        }
        let press = 90 * 333_333;
        assert_eq!(w.step([(1, press - 5_000_000), (0, press)], &taps), vec![(press, 92 * 333_333)]);
        // A red cross while Flash is disabled, then ready again: nothing.
        let mut w = FlashWatch::default();
        w.set_player(&serde_json::json!({"summonerSpells": {"summonerSpellTwo": {"displayName": "Flash"}}}));
        let taps: [Samples; 2] = Default::default();
        for k in 1..300 {
            taps[1].push(k * 333_333, Measure { neutral: 0.05, colour: 54.0, ..Default::default() });
        }
        assert!(w.step([(1, 90 * 333_333)], &taps).is_empty());
        // The hourglass dimmed (Jhin's ultimate) and back, with a stray press: nothing.
        let mut w = FlashWatch::default();
        w.set_player(&serde_json::json!({"summonerSpells": {"summonerSpellOne": {"displayName": "Flash"}}}));
        let taps: [Samples; 2] = Default::default();
        for k in 1..300 {
            let (neutral, colour) = if (60..90).contains(&k) { (0.15, 30.0) } else { (0.55, 3.0) };
            taps[0].push(k * 333_333, Measure { neutral, colour, ..Default::default() });
        }
        assert!(w.step([(0, 89 * 333_333)], &taps).is_empty());
    }

    #[test]
    fn a_charge_fills_blue_for_a_second() {
        let mut w = FlashWatch::default();
        w.set_player(&serde_json::json!({"summonerSpells": {"summonerSpellOne": {"displayName": "Flash"}}}));
        let taps: [Samples; 2] = Default::default();
        for k in 1..300 {
            let blue = if (92..105).contains(&k) { 0.8 } else { 0.02 };
            taps[0].push(k * 333_333, Measure { blue, colour: 80.0, ..Default::default() });
        }
        assert_eq!(w.step([(0, 91 * 333_333)], &taps), vec![(91 * 333_333, 92 * 333_333)]);
    }
}

//! Close calls: you lived through a fight at very low health, or got a kill while nearly dead. From the
//! active player's health in the Live Client Data API (/activeplayer), read twice a second while
//! recording. Health samples and kills are both in video seconds.

use std::collections::VecDeque;

/// Below this share of max health, a fight you live through is a close call.
const LOW: f32 = 0.10;
/// A kill made while below this share of max health is a clutch kill.
const CLUTCH: f32 = 0.25;
/// Still alive this long after the lowest point (or the kill), with no death: you made it through the fight.
/// Arena fights run on after a low point; a death 7 s later is the same fight lost.
const SURVIVE: f64 = 15.0;
/// When the game ends first (the last round won at low health), alive this long is enough.
const SURVIVE_END: f64 = 5.0;
/// Judge a moment this long after it: `SURVIVE`, plus time for a death event to come in.
const SETTLE: f64 = SURVIVE + 2.0;
/// A close call and a clutch kill this close together are one moment (the kill names it).
const MERGE: f64 = 10.0;
/// At most one mark this often: low health can last, and one mark per fight is enough.
const GAP: f64 = 15.0;
/// Health kept to look up the health at a kill.
const KEEP: f64 = 40.0;
/// After a low spell, health must climb back to this share before another one can start: health held
/// low (Arena keeps it through the shop phase) is one moment, not one every `GAP`.
const RESET: f32 = 0.3;
/// A death this long before a low reading means the reading came after it: in Arena the API keeps
/// the health you died with, not 0. Death events also arrive a second or so late.
const DEATH_LAG: f64 = 3.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    /// Video seconds: the lowest point, or the clutch kill.
    pub t: f64,
    pub clutch: bool,
    /// Lowest share of max health around the moment.
    pub health: f32,
}

impl Mark {
    pub fn label(&self) -> String {
        let pct = (self.health * 100.0).round().max(1.0);
        format!("{} · {pct:.0}% health", if self.clutch { "Clutch kill" } else { "Close call" })
    }
}

pub struct CloseCalls {
    /// (video seconds, share of max health; 0 when dead).
    health: VecDeque<(f64, f32)>,
    /// The lowest point of the current spell below `LOW`.
    low: Option<(f64, f32)>,
    /// Kills not judged yet.
    kills: Vec<f64>,
    /// The player's deaths (video seconds), from the event feed.
    deaths: Vec<f64>,
    /// Dead (by the event feed) and not healed since: readings say nothing about a fight.
    down: bool,
    /// Health has been at `RESET` or more since the last low spell began.
    armed: bool,
    /// Judged moments waiting for a later one to merge with.
    found: Vec<Mark>,
    last: f64,
    /// Health readings so far (the log shows them, to tell the API answered).
    pub readings: u32,
}

impl Default for CloseCalls {
    fn default() -> Self {
        CloseCalls {
            health: VecDeque::new(),
            low: None,
            kills: Vec::new(),
            deaths: Vec::new(),
            down: false,
            armed: true,
            found: Vec::new(),
            last: f64::NEG_INFINITY,
            readings: 0,
        }
    }
}

impl CloseCalls {
    /// A health reading at video time `t`.
    pub fn health(&mut self, t: f64, current: f64, max: f64) {
        if !(max > 0.0) || !current.is_finite() {
            return;
        }
        let share = (current / max).clamp(0.0, 1.0) as f32;
        self.readings += 1;
        self.health.push_back((t, share));
        while self.health.front().is_some_and(|h| t - h.0 > KEEP) {
            self.health.pop_front();
        }
        if share >= RESET {
            self.armed = true;
            self.down = false;
        }
        if share <= 0.0 {
            // Died: that fight was not survived.
            self.low = None;
        } else if self.down || share >= LOW {
        } else if let Some(l) = self.low {
            if share < l.1 {
                self.low = Some((t, share));
            }
        } else if self.armed {
            self.low = Some((t, share));
            self.armed = false;
        }
    }

    /// One of the player's deaths, at video time `t` (it may come a second or so after the readings).
    pub fn death(&mut self, t: f64) {
        self.deaths.push(t);
        self.down = true;
        if self.low.is_some_and(|l| l.0 >= t - DEATH_LAG) {
            self.low = None;
        }
    }

    /// One of the player's kills, at video time `t`.
    pub fn kill(&mut self, t: f64) {
        self.kills.push(t);
    }

    /// Alive from `from` for `SURVIVE` (no reading at 0, no death), with readings that far on; at the end of
    /// the game (`end`), readings `SURVIVE_END` on are enough.
    fn lived(&self, from: f64, end: bool) -> bool {
        let to = from + SURVIVE;
        self.health.back().is_some_and(|h| h.0 >= if end { from + SURVIVE_END } else { to })
            && !self.health.iter().any(|h| h.0 >= from && h.0 <= to && h.1 <= 0.0)
            && !self.deaths.iter().any(|&d| d >= from - DEATH_LAG && d <= to)
    }

    /// The moments settled by video time `now`, oldest first. At the end of the game, pass infinity.
    pub fn poll(&mut self, now: f64) -> Vec<Mark> {
        let end = now == f64::INFINITY;
        if let Some((t, share)) = self.low {
            if now - t >= SETTLE {
                if self.lived(t, end) {
                    self.found.push(Mark { t, clutch: false, health: share });
                }
                self.low = None;
            }
        }
        for k in std::mem::take(&mut self.kills) {
            if now - k < SETTLE {
                self.kills.push(k);
                continue;
            }
            let at = self.health.iter().filter(|h| h.0 >= k - 1.5 && h.0 <= k + 0.5 && h.1 > 0.0).map(|h| h.1).fold(f32::INFINITY, f32::min);
            if at < CLUTCH && self.lived(k, end) {
                self.found.push(Mark { t: k, clutch: true, health: at });
            }
        }
        self.found.sort_by(|a, b| a.t.total_cmp(&b.t));
        let mut out = Vec::new();
        while let Some(first) = self.found.first().copied() {
            // A later moment of the same fight may still join this one.
            if now - first.t < SETTLE + MERGE {
                break;
            }
            let group: Vec<Mark> = self.found.iter().copied().filter(|m| m.t - first.t <= MERGE).collect();
            self.found.retain(|m| m.t - first.t > MERGE);
            let lowest = group.iter().map(|m| m.health).fold(f32::INFINITY, f32::min);
            let m = Mark { health: lowest, ..group.iter().copied().find(|m| m.clutch).unwrap_or(first) };
            if m.t - self.last >= GAP {
                self.last = m.t;
                out.push(m);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Readings twice a second from `from` to `to` following `f(t)` (share of 1000 max health).
    fn feed(c: &mut CloseCalls, from: f64, to: f64, f: impl Fn(f64) -> f64) {
        let mut t = from;
        while t <= to {
            c.health(t, f(t) * 1000.0, 1000.0);
            t += 0.5;
        }
    }

    #[test]
    fn a_low_point_you_live_through() {
        let mut c = CloseCalls::default();
        feed(&mut c, 0.0, 40.0, |t| if (10.0..12.0).contains(&t) { 0.06 } else if t > 12.0 && t < 15.0 { 0.2 } else { 0.9 });
        let m = c.poll(f64::INFINITY);
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].t, m[0].clutch), (10.0, false));
        assert_eq!(m[0].label(), "Close call · 6% health");
    }

    #[test]
    fn dying_after_the_low_point_is_no_close_call() {
        let mut c = CloseCalls::default();
        feed(&mut c, 0.0, 40.0, |t| if (10.0..13.0).contains(&t) { 0.05 } else if (13.0..25.0).contains(&t) { 0.0 } else { 1.0 });
        assert!(c.poll(f64::INFINITY).is_empty());
    }

    #[test]
    fn a_kill_at_low_health_names_the_moment() {
        let mut c = CloseCalls::default();
        feed(&mut c, 0.0, 40.0, |t| if (8.0..9.0).contains(&t) { 0.04 } else if (9.0..14.0).contains(&t) { 0.18 } else { 0.9 });
        c.kill(11.0);
        let m = c.poll(f64::INFINITY);
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!((m[0].t, m[0].clutch), (11.0, true));
        assert_eq!(m[0].label(), "Clutch kill · 4% health");
    }

    #[test]
    fn a_kill_at_good_health_is_nothing() {
        let mut c = CloseCalls::default();
        feed(&mut c, 0.0, 40.0, |_| 0.6);
        c.kill(11.0);
        assert!(c.poll(f64::INFINITY).is_empty());
    }

    #[test]
    fn one_mark_per_fight_and_marks_settle_late() {
        // As the recorder does it: a reading every 0.5 s, a poll every second.
        // Two dips 6 s apart (one fight), then another fight 50 s later.
        let mut c = CloseCalls::default();
        let mut got = Vec::new();
        for i in 0..=240 {
            let t = i as f64 * 0.5;
            let share = if (10.0..10.5).contains(&t) || (16.0..16.5).contains(&t) { 0.08 } else if (60.0..61.0).contains(&t) { 0.03 } else { 0.7 };
            c.health(t, share * 1000.0, 1000.0);
            if i % 2 == 0 {
                let m = c.poll(t);
                if t < 10.0 + SETTLE + MERGE {
                    assert!(m.is_empty(), "settled too early at {t}: a clutch kill could still join");
                }
                got.extend(m.into_iter().map(|m| m.t));
            }
        }
        assert_eq!(got, vec![10.0, 60.0]);
    }

    #[test]
    fn arena_keeps_the_health_you_died_with() {
        // Arena: you die at 4% and the API keeps saying 4% through the shop until the next round heals
        // you. The death comes from the event feed a second late. As the recorder does it.
        let mut c = CloseCalls::default();
        let mut got = Vec::new();
        for i in 0..=200 {
            let t = i as f64 * 0.5;
            let share = if (10.0..70.0).contains(&t) { 0.04 } else { 1.0 };
            c.health(t, share * 1000.0, 1000.0);
            if t == 11.0 {
                c.death(9.6);
            }
            if i % 2 == 0 {
                got.extend(c.poll(t));
            }
        }
        got.extend(c.poll(f64::INFINITY));
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn low_health_held_through_the_shop_is_one_mark() {
        // You live through the round at 4% and the shop keeps that health for a minute: one mark.
        let mut c = CloseCalls::default();
        feed(&mut c, 0.0, 100.0, |t| if (10.0..70.0).contains(&t) { 0.04 } else { 1.0 });
        let m = c.poll(f64::INFINITY);
        assert_eq!(m.iter().map(|m| m.t).collect::<Vec<_>>(), vec![10.0]);
    }

    #[test]
    fn a_kill_just_before_dying_is_no_clutch_kill() {
        let mut c = CloseCalls::default();
        feed(&mut c, 0.0, 40.0, |t| if (8.0..30.0).contains(&t) { 0.05 } else { 1.0 });
        c.kill(9.0);
        c.death(11.0);
        assert!(c.poll(f64::INFINITY).is_empty());
    }

    #[test]
    fn dying_seven_seconds_later_is_the_same_fight_lost() {
        // Down to 6% and alive 5 s, then dead 7 s after the low point: no close call. Arena keeps the health
        // you died with (not 0), so only the death event tells.
        let mut c = CloseCalls::default();
        let mut got = Vec::new();
        for i in 0..=120 {
            let t = i as f64 * 0.5;
            let share = if (10.0..13.0).contains(&t) { 0.06 } else if (13.0..40.0).contains(&t) { 0.2 } else { 1.0 };
            c.health(t, share * 1000.0, 1000.0);
            if t == 18.0 {
                c.death(17.0);
            }
            if i % 2 == 0 {
                got.extend(c.poll(t));
            }
        }
        got.extend(c.poll(f64::INFINITY));
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn the_game_ending_soon_after_still_counts() {
        // The last round won at 5%: the game ends 7 s later.
        let mut c = CloseCalls::default();
        feed(&mut c, 0.0, 17.0, |t| if (10.0..11.0).contains(&t) { 0.05 } else { 0.3 });
        let m = c.poll(f64::INFINITY);
        assert_eq!(m.iter().map(|m| m.t).collect::<Vec<_>>(), vec![10.0]);
    }

    #[test]
    fn no_readings_after_the_moment_means_no_mark() {
        // The game ended (or the API went away) right after the low point: we can't tell it was survived.
        let mut c = CloseCalls::default();
        feed(&mut c, 0.0, 11.0, |t| if t >= 10.0 { 0.05 } else { 0.8 });
        assert!(c.poll(f64::INFINITY).is_empty());
    }
}

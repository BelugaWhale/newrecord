//! Ultimate casts, from the R ability icon. When an ultimate is cast, its icon fills with the dark
//! blue cooldown colour (about 80% of the tapped area, around the white seconds). That moment is
//! found in the R icon taps and given to the R press that caused it; the marker goes at the press.
//!
//! Most ultimates start their cooldown within a second of the press; some only when their effect
//! ends (Rengar: when his camouflage ends, 2-12 s later; Jhin: after his 4 shots, up to 10 s, with
//! the picture darkened by the channel until about 1 s after). So a cooldown start is matched to a
//! press up to `MAX_DELAY` earlier: the press that ended the last time R was ready (the key label
//! under the icon is gold then; grey on cooldown, while casting or recasting, and when disabled).
//! One ready time gives one cast, so recasts (Jhin's shots, a recast's own short timer) never make a
//! second marker.
//!
//! Checked against the video of 9 Arena games (Jax, Illaoi, Rengar, Renekton; 311 R presses, 106
//! casts): all found, no false ones; Yuumi (25 presses, 9 casts, a 3.5 s channel) and 2 Jhin games
//! (517 presses, 31 casts): all found, each on the press that started it (Jhin: his first shot).
//! What does not look like a cast:
//! - presses that cast nothing (ult on cooldown, not learned, disabled, dead, in the shop);
//! - cooldown-reduction flashes (the fill whitens for 0.1 s, then shows less blue): the icon must
//!   have been without fill for `LOW_FOR` and the new fill must be nearly full, or stay a while;
//! - screen transitions between rounds (a blue flash of 0.1 s): the fill must last, not all blue.

use crate::tap::Measure;
use std::collections::VecDeque;

/// Blue share below which the icon shows no fresh cooldown (ready, disabled, or a cooldown nearly over).
const LOW: f32 = 0.3;
/// The icon must have shown no fresh cooldown this long before (QPC 100 ns).
const LOW_FOR: i64 = 5_000_000;
/// Low samples with fill in between for longer than this belong to separate low runs (two
/// cooldown-reduction flashes in a row are not a low run); so do low samples further apart than `GAP`
/// (the taps can skip frames when the GPU is busy).
const MERGE: i64 = 1_500_000;
const GAP: i64 = 5_000_000;
/// A fresh cooldown fill: 0.75-0.85 of the area with a two-digit number, a little less with three.
const HIGH: f32 = 0.65;
/// ... reached within this time of the last low sample (a cast fills the icon from one frame to the
/// next; Jhin's cooldown shows through the darkness of his channel as it fades, over about 0.6 s).
const RISE: i64 = 10_000_000;
/// ... and kept this long, never below `HOLD_MIN` (a cooldown reset by a takedown has lasted 0.57 s;
/// blue screen flashes last up to 0.17 s) and never all blue (flashes are; the seconds are white).
const HOLD: i64 = 4_000_000;
const HOLD_MIN: f32 = 0.6;
const FULL: f32 = 0.95;
/// Or: a fill of at least `HIGH_LONG` that stays above `LOW` (and not all blue) for `LONG`, leaving
/// that range at most `BLIP` at a time (takedown refunds right after the cast, or while Jhin's
/// channel still darkens the icon, leave less fill and flash).
const HIGH_LONG: f32 = 0.5;
const LONG: i64 = 15_000_000;
const BLIP: i64 = 2_000_000;

/// Longest time from the R press to the cooldown start (Rengar: 2 s delay + camouflage up to 20 s).
pub const MAX_DELAY: i64 = 250_000_000;
/// A cooldown may show this much before the press's time stamp (the two clocks are read apart).
const EARLY: i64 = 1_500_000;
/// Presses closer than this form one burst (a player presses R several times for one cast).
const BURST: i64 = 10_000_000;
/// The key label is gold (R ready) when this share of its area is.
const GOLD: f32 = 0.05;
/// Gold samples closer than this form one ready run (a flash may hide the label for a moment).
const JOIN: i64 = 3_000_000;
/// The icon shows a press within this (the clocks of presses and frames are also read apart).
const LAT: i64 = 3_000_000;

/// League's HUD scale the R icon tap (`tap::Region::R_ICON`) was placed for. It is in units of the
/// picture height, so any resolution of that shape works (checked: 3840x2160 live, 1920x1080 video);
/// another HUD scale moves and resizes the icon.
const HUD_SCALE: f32 = 0.21;

/// Whether the R icon tap sits on the icon in this player's HUD (League's HUD scale setting).
/// Ultimates are only looked for then.
pub fn taps_placed_for_this_hud() -> bool {
    match crate::lcu::hud_scale() {
        Some(s) if (s - HUD_SCALE).abs() <= 0.015 => true,
        s => {
            log::info!("ultimates not detected: League HUD scale {s:?}, the R icon tap is placed for {HUD_SCALE}");
            false
        }
    }
}

/// What a fresh cooldown looks like in one measure of an icon, and the levels above.
#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub value: fn(&Measure) -> f32,
    pub low: f32,
    pub high: f32,
    pub hold_min: f32,
    pub full: f32,
    pub high_long: f32,
    /// The fill must reach `high` within this of the last low sample, and hold this long (QPC 100 ns).
    pub rise: i64,
    pub hold: i64,
}

fn blue(m: &Measure) -> f32 {
    m.blue
}

/// The blue cooldown fill (R, and most icons).
pub const FILL: Look = Look { value: blue, low: LOW, high: HIGH, hold_min: HOLD_MIN, full: FULL, high_long: HIGH_LONG, rise: RISE, hold: HOLD };

/// Finds the moments an icon (the R icon unless told) fills with a fresh cooldown.
pub struct CooldownTracker {
    look: Look,
    last_t: i64,
    /// The current run of low samples: first and last time, and the first fill sample since.
    low: Option<(i64, i64)>,
    fill: Option<i64>,
    /// A nearly full fill that began at this time and is being held (`HOLD`).
    full: Option<i64>,
    /// A fill that began at this time and is being held (`LONG`), and since when it is out of range.
    long: Option<i64>,
    off: Option<i64>,
}

impl Default for CooldownTracker {
    fn default() -> Self {
        Self::new(FILL)
    }
}

impl CooldownTracker {
    pub fn new(look: Look) -> Self {
        Self { look, last_t: 0, low: None, fill: None, full: None, long: None, off: None }
    }

    /// Time of the newest sample fed so far.
    pub fn last_t(&self) -> i64 {
        self.last_t
    }

    /// Feeds R icon samples (QPC time, measure); returns the times fresh cooldowns started. A start
    /// is returned once its fill has lasted `HOLD` (or `LONG`).
    pub fn feed(&mut self, samples: &[(i64, Measure)]) -> Vec<i64> {
        let mut starts = Vec::new();
        for &(t, m) in samples {
            if t <= self.last_t {
                continue;
            }
            self.last_t = t;
            let k = self.look;
            let b = (k.value)(&m);
            if b < k.hold_min || b > k.full {
                self.full = None;
            }
            if self.long.is_some() {
                if b < k.low || b > k.full {
                    if t - *self.off.get_or_insert(t) > BLIP {
                        self.long = None;
                    }
                } else {
                    self.off = None;
                }
            }
            let held = self.full.is_some_and(|c| t - c >= k.hold) || (self.off.is_none() && self.long.is_some_and(|c| t - c >= LONG));
            if held {
                starts.extend(self.full.into_iter().chain(self.long).min());
                (self.full, self.long, self.off) = (None, None, None);
            }
            if b < k.low {
                self.low = match self.low {
                    Some((from, last)) if t - last <= GAP && self.fill.map_or(true, |f| t - f <= MERGE) => Some((from, t)),
                    _ => Some((t, t)),
                };
                self.fill = None;
            } else if let Some((from, last)) = self.low {
                self.fill.get_or_insert(t);
                if t - last <= k.rise && last - from >= LOW_FOR {
                    if b >= k.high_long && self.long.is_none() {
                        (self.long, self.off) = (Some(t), None);
                    }
                    if b >= k.high && self.full.is_none() {
                        self.full = Some(t);
                    }
                }
                if b >= k.high || t - last > k.rise {
                    (self.low, self.fill) = (None, None);
                }
            }
        }
        starts
    }
}

/// When R was ready: runs of R key label samples that were gold (first and last time), recent ones.
#[derive(Default)]
pub struct ReadyRuns {
    last_t: i64,
    runs: VecDeque<(i64, i64)>,
}

impl ReadyRuns {
    /// Time of the newest sample fed so far.
    pub fn last_t(&self) -> i64 {
        self.last_t
    }

    /// Feeds R key label samples (QPC time, measure).
    pub fn feed(&mut self, samples: &[(i64, Measure)]) {
        for &(t, m) in samples {
            if t <= self.last_t {
                continue;
            }
            self.last_t = t;
            if m.gold >= GOLD {
                match self.runs.back_mut() {
                    Some(r) if t - r.1 <= JOIN => r.1 = t,
                    _ => self.runs.push_back((t, t)),
                }
            }
        }
        while self.runs.front().is_some_and(|r| r.1 < self.last_t - 2 * MAX_DELAY) {
            self.runs.pop_front();
        }
    }

    /// The last ready run that ended by `t`, if it ended after `t - MAX_DELAY`.
    fn last_by(&self, t: i64) -> Option<(i64, i64)> {
        self.runs.iter().rev().find(|r| r.1 <= t).filter(|r| r.1 >= t - MAX_DELAY).copied()
    }
}

/// What a cooldown start was given to.
#[derive(Debug, PartialEq, Eq)]
pub enum Cast {
    /// A cast by the R press at this time.
    Press(i64),
    /// R was not ready since the last cast: the same cast (a recast, or its cooldown after a recast timer).
    Same,
    /// No R press before it.
    NoPress,
}

/// Gives cooldown starts to the R presses that cast them, one cast per time R was ready.
pub struct CastMatcher {
    /// The last press given to a cast so far: later casts take later presses.
    used: i64,
    /// The ready run the last cast came from.
    used_run: Option<(i64, i64)>,
    max_delay: i64,
}

impl Default for CastMatcher {
    fn default() -> Self {
        Self::with_max_delay(MAX_DELAY)
    }
}

impl CastMatcher {
    /// Matches cooldowns to presses at most `max_delay` (QPC 100 ns) before them.
    pub fn with_max_delay(max_delay: i64) -> Self {
        Self { used: i64::MIN, used_run: None, max_delay }
    }

    /// The cast whose cooldown started at `start` (`presses` in time order). Of the presses in
    /// [start - max delay, start + EARLY] not given to an earlier cast, those around the last ready
    /// run (or all of them if none was seen there): the first of their last burst.
    pub fn cast(&mut self, presses: &[i64], start: i64, ready: &ReadyRuns) -> Cast {
        let run = ready.last_by(start + EARLY);
        if run.is_some() && run == self.used_run {
            return Cast::Same;
        }
        let span: Vec<i64> = presses.iter().copied().filter(|&p| p > self.used && p >= start - self.max_delay && p <= start + EARLY).collect();
        let Some(&last) = span.last() else { return Cast::NoPress };
        let near: Vec<i64> = match run {
            Some((from, to)) => span.iter().copied().filter(|&p| p >= from - LAT && p <= to + LAT).collect(),
            None => Vec::new(),
        };
        let c = if near.is_empty() { &span } else { &near };
        let mut k = c.len() - 1;
        while k > 0 && c[k] - c[k - 1] <= BURST {
            k -= 1;
        }
        (self.used, self.used_run) = (last, run);
        Cast::Press(c[k])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 10_000_000;

    fn m(blue: f32) -> Measure {
        Measure { blue, ..Default::default() }
    }

    /// 30 Hz samples from `from` seconds, one blue value per piece: (seconds, blue).
    fn run(pieces: &[(f64, f32)]) -> Vec<(i64, Measure)> {
        let mut v = Vec::new();
        let mut t = 1.0;
        for &(secs, blue) in pieces {
            let end = t + secs;
            while t < end - 1e-9 {
                v.push(((t * S as f64) as i64, m(blue)));
                t += 1.0 / 30.0;
            }
        }
        v
    }

    fn starts(pieces: &[(f64, f32)]) -> Vec<f64> {
        let mut c = CooldownTracker::default();
        let s = run(pieces);
        // Fed in pieces of a second, as the recorder does.
        s.chunks(30).flat_map(|ch| c.feed(ch)).map(|t| t as f64 / S as f64).collect()
    }

    #[test]
    fn cast_fills_the_icon() {
        // Ready (a little blue in the art) for 3 s, then the cooldown: full fill draining slowly.
        let s = starts(&[(3.0, 0.12), (5.0, 0.8), (5.0, 0.6), (5.0, 0.2)]);
        assert_eq!(s.len(), 1);
        assert!((s[0] - 4.0).abs() < 0.05, "{s:?}");
        // A cooldown reset by a takedown half a second after the cast.
        assert_eq!(starts(&[(3.0, 0.0), (0.5, 0.78), (3.0, 0.0)]).len(), 1);
        // A takedown refund 0.3 s after the cast: a flash, then less fill.
        assert_eq!(starts(&[(3.0, 0.0), (0.3, 0.72), (0.1, 0.03), (3.0, 0.51)]).len(), 1);
    }

    #[test]
    fn sparse_taps() {
        // The taps skip frames when the GPU is busy: 5 samples a second still find a cast.
        let mut c = CooldownTracker::default();
        let s: Vec<_> = run(&[(3.0, 0.05), (5.0, 0.8)]).into_iter().step_by(6).collect();
        assert_eq!(c.feed(&s).len(), 1);
    }

    #[test]
    fn jhin_channel() {
        // Ready, the first shot's 1 s recast timer (bright for 0.2 s, then the channel darkens the
        // picture), dark for 6 s (more shots), the cooldown appearing as the darkness fades.
        let jhin = [(3.0, 0.0), (0.2, 0.75), (0.2, 0.37), (6.0, 0.0), (0.1, 0.15), (0.1, 0.43), (0.1, 0.62), (5.0, 0.72)];
        let s = starts(&jhin);
        assert_eq!(s.len(), 1);
        assert!((s[0] - 10.6).abs() < 0.1, "{s:?}");
        // A takedown refund during the channel: the cooldown appears at only 0.58.
        assert_eq!(starts(&[(3.0, 0.0), (6.0, 0.0), (0.1, 0.15), (0.2, 0.4), (5.0, 0.58)]).len(), 1);
    }

    #[test]
    fn flashes_and_refunds_are_not_casts() {
        // A 0.1 s blue flash between rounds.
        assert!(starts(&[(3.0, 0.0), (0.1, 1.0), (3.0, 0.0)]).is_empty());
        // A cooldown-reduction flash: the fill whitens for 0.1 s and comes back thinner.
        assert!(starts(&[(3.0, 0.1), (5.0, 0.8), (0.1, 0.1), (3.0, 0.55), (3.0, 0.1)]).len() == 1);
        // Two of them half a second apart.
        assert!(starts(&[(3.0, 0.1), (5.0, 0.8), (0.1, 0.2), (0.4, 0.55), (0.1, 0.2), (3.0, 0.5)]).len() == 1);
        // A fill that comes back nearly full after a short dip is still the same cooldown.
        assert!(starts(&[(3.0, 0.1), (5.0, 0.8), (0.1, 0.1), (3.0, 0.75)]).len() == 1);
        // A slow fade in (no jump from low to full within a second).
        assert!(starts(&[(3.0, 0.0), (1.5, 0.45), (3.0, 0.8)]).is_empty());
        // A longer all-blue flash.
        assert!(starts(&[(3.0, 0.0), (0.3, 1.0), (3.0, 0.0)]).is_empty());
    }

    fn secs(v: &[f64]) -> Vec<i64> {
        v.iter().map(|s| (s * S as f64) as i64).collect()
    }

    fn ready(runs: &[(f64, f64)]) -> ReadyRuns {
        let mut r = ReadyRuns::default();
        let mut t = 0.0;
        while t < 35.0 {
            let gold = if runs.iter().any(|&(a, b)| a <= t && t <= b) { 0.2 } else { 0.0 };
            r.feed(&[((t * S as f64) as i64 + 1, Measure { gold, ..Default::default() })]);
            t += 1.0 / 30.0;
        }
        r
    }

    #[test]
    fn presses_matched_to_cooldowns() {
        let p = secs(&[10.0, 10.2, 10.35, 40.0, 41.5, 41.7, 60.0]);
        let at = |s: f64| (s * S as f64) as i64;
        // Without the key label seen: of the presses before, the first of the last burst.
        let none = ReadyRuns::default();
        let mut m = CastMatcher::default();
        // Jax: cooldown 0.3 s after a burst of three presses: the first of them.
        assert_eq!(m.cast(&p, at(10.6), &none), Cast::Press(at(10.0)));
        // Rengar: cooldown 12 s after the press, a second burst in between: the last burst.
        assert_eq!(m.cast(&p, at(53.0), &none), Cast::Press(at(41.5)));
        // No press in the 25 s before: no cast.
        assert_eq!(m.cast(&p, at(90.0), &none), Cast::NoPress);
        // Presses already used don't count again.
        assert_eq!(m.cast(&p, at(10.5), &none), Cast::NoPress);
    }

    #[test]
    fn casts_start_when_r_was_last_ready() {
        let at = |s: f64| (s * S as f64) as i64;
        // Jhin: R ready until his first shot at 20.0, shots every 1-1.8 s, the cooldown from 29.
        let p = secs(&[18.0, 20.0, 20.1, 21.5, 23.3, 24.6, 24.7, 26.0]);
        let r = ready(&[(19.0, 20.05)]);
        let mut m = CastMatcher::default();
        assert_eq!(m.cast(&p, at(29.0), &r), Cast::Press(at(20.0)));
        // A recast's timer seen as a cooldown, then the cooldown: R was not ready in between.
        let mut m = CastMatcher::default();
        assert_eq!(m.cast(&p, at(21.0), &r), Cast::Press(at(20.0)));
        assert_eq!(m.cast(&p, at(29.0), &r), Cast::Same);
        // Ready again (a takedown reset), cast again: a second cast.
        let p = secs(&[20.0, 21.0, 22.0]);
        let r = ready(&[(19.0, 20.05), (21.5, 22.05)]);
        let mut m = CastMatcher::default();
        assert_eq!(m.cast(&p, at(20.1), &r), Cast::Press(at(20.0)));
        assert_eq!(m.cast(&p, at(22.1), &r), Cast::Press(at(22.0)));
    }
}

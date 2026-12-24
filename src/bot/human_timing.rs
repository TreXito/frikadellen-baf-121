//! Timing for the GUI steps a player paces by eye, drawn so it looks human.
//!
//! Human reaction and pointing times are right-skewed (a log-normal fits
//! them well), with a spread of roughly 20-40% of the median and a rare long
//! hesitation. The fixed sleeps and the bounded `base + 0-60%` jitter they
//! replace had no tail and a spread of 1-3%, which any packet log shows.
//!
//! Only pure functions live here; the waiting is done in `client.rs`. None of
//! this is used on the non-bed AH buy path (flip → `/viewauction` → buy →
//! confirm), whose speed decides how many flips are won.

use rand::Rng;
use std::time::Duration;

/// Log-normal spread of a GUI pause.
const PAUSE_SIGMA: f64 = 0.3;
/// No GUI pause is shorter than this: a visual reaction takes ~190-230 ms.
const PAUSE_FLOOR_MS: u64 = 180;
/// A pause is never shorter than 3/5 of its median, nor longer than 3x.
const PAUSE_FLOOR_FIFTHS: u64 = 3;
const PAUSE_CAP_FACTOR: u64 = 3;

/// Chance that a pause gets an extra hesitation on top.
const HESITATION_CHANCE: f64 = 0.04;
const HESITATION_MIN_MS: u64 = 800;
const HESITATION_MAX_MS: u64 = 2_500;

/// Wait before `/viewauction` on a bed flip (auction still in its grace
/// period). The buy is timed to the bed end anyway, so this costs no wins.
const BED_VIEW_MEDIAN_MS: f64 = 900.0;
const BED_VIEW_SIGMA: f64 = 0.35;
/// `/viewauction` still goes out at least this long before `purchaseAt`.
pub const BED_VIEW_MIN_LEAD_MS: i64 = 1_200;
/// The bed wait is never longer than this.
pub const BED_VIEW_MAX_MS: u64 = 2_000;
/// The grace period is 20 s, so a `purchaseAt` further ahead means a clock
/// is off: no wait then.
const BED_VIEW_MAX_AHEAD_MS: i64 = 25_000;

/// Sign typing: reading the prompt, then one keystroke per character.
const TYPING_BASE_MS: u64 = 500;
const TYPING_CHAR_MEDIAN_MS: f64 = 160.0;
const TYPING_CHAR_SIGMA: f64 = 0.2;
const TYPING_CHAR_MIN_MS: u64 = 110;
const TYPING_CHAR_MAX_MS: u64 = 220;
pub const TYPING_MAX_MS: u64 = 2_500;

/// A fixed timer is stretched or shrunk by a factor in this range.
const INTERVAL_FACTOR_MIN: f64 = 0.7;
const INTERVAL_FACTOR_MAX: f64 = 1.5;

/// Coflnet's autotip `/tip` runs at most once per this many minutes.
const TIP_GAP_MIN_SECS: u64 = 45 * 60;
const TIP_GAP_MAX_SECS: u64 = 90 * 60;

/// A standard normal draw (Box-Muller).
fn std_normal<R: Rng + ?Sized>(rng: &mut R) -> f64 {
    // 1 - [0, 1) is (0, 1], so ln() stays finite
    let u1 = 1.0 - rng.random::<f64>();
    let u2 = rng.random::<f64>();
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

/// A log-normal draw with the given median and sigma.
fn log_normal<R: Rng + ?Sized>(rng: &mut R, median: f64, sigma: f64) -> f64 {
    median * (sigma * std_normal(rng)).exp()
}

/// Bounds of a GUI pause with this median: `(floor, cap)` in ms.
pub fn pause_bounds_ms(median_ms: u64) -> (u64, u64) {
    let floor = PAUSE_FLOOR_MS.max(median_ms.saturating_mul(PAUSE_FLOOR_FIFTHS) / 5);
    let cap = median_ms.saturating_mul(PAUSE_CAP_FACTOR).max(floor);
    (floor, cap)
}

/// One GUI pause in ms: log-normal around `median_ms`, clamped to
/// [`pause_bounds_ms`]. No hesitation; see [`hesitation_ms`].
pub fn pause_ms<R: Rng + ?Sized>(rng: &mut R, median_ms: u64) -> u64 {
    let (floor, cap) = pause_bounds_ms(median_ms);
    let drawn = log_normal(rng, median_ms as f64, PAUSE_SIGMA);
    (drawn.round() as u64).clamp(floor, cap)
}

/// The occasional extra hesitation, in ms: `None` most of the time.
pub fn hesitation_ms<R: Rng + ?Sized>(rng: &mut R) -> Option<u64> {
    rng.random_bool(HESITATION_CHANCE)
        .then(|| rng.random_range(HESITATION_MIN_MS..=HESITATION_MAX_MS))
}

/// Longest bed wait the slack allows: `/viewauction` must still go out
/// [`BED_VIEW_MIN_LEAD_MS`] before `purchaseAt`, and the wait is at most
/// [`BED_VIEW_MAX_MS`]. 0 when there is not that much slack.
pub fn bed_view_room_ms(purchase_at_in_ms: i64) -> u64 {
    u64::try_from(purchase_at_in_ms.saturating_sub(BED_VIEW_MIN_LEAD_MS))
        .unwrap_or(0)
        .min(BED_VIEW_MAX_MS)
}

/// How long to wait before `/viewauction` for a flip whose `purchaseAt` is
/// `purchase_at_in_ms` away (signed, `None` = unknown). `None` means send at
/// once: no `purchaseAt`, one too close for a bed wait (every non-bed flip
/// has its `purchaseAt` in the past) or one implausibly far ahead.
pub fn bed_view_delay<R: Rng + ?Sized>(
    rng: &mut R,
    purchase_at_in_ms: Option<i64>,
) -> Option<Duration> {
    let ahead = purchase_at_in_ms?;
    let room = bed_view_room_ms(ahead);
    if room == 0 || ahead > BED_VIEW_MAX_AHEAD_MS {
        return None;
    }
    let drawn = log_normal(rng, BED_VIEW_MEDIAN_MS, BED_VIEW_SIGMA).round() as u64;
    Some(Duration::from_millis(drawn.min(room)))
}

/// How long typing `chars` characters into a sign takes, in ms.
pub fn typing_ms<R: Rng + ?Sized>(rng: &mut R, chars: usize) -> u64 {
    let keys: u64 = (0..chars)
        .map(|_| {
            (log_normal(rng, TYPING_CHAR_MEDIAN_MS, TYPING_CHAR_SIGMA).round() as u64)
                .clamp(TYPING_CHAR_MIN_MS, TYPING_CHAR_MAX_MS)
        })
        .sum();
    (TYPING_BASE_MS + keys).min(TYPING_MAX_MS)
}

/// A fixed timer, stretched or shrunk at random, drawn again every time.
pub fn jitter_interval<R: Rng + ?Sized>(rng: &mut R, interval: Duration) -> Duration {
    interval.mul_f64(rng.random_range(INTERVAL_FACTOR_MIN..=INTERVAL_FACTOR_MAX))
}

/// The gap until the next `/tip` may run.
pub fn tip_gap<R: Rng + ?Sized>(rng: &mut R) -> Duration {
    Duration::from_secs(rng.random_range(TIP_GAP_MIN_SECS..=TIP_GAP_MAX_SECS))
}

/// Whether a `/tip` may run at `now`, given the earliest time the last one
/// allowed (`None` = no tip yet).
pub fn tip_allowed(next_allowed: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    next_allowed.is_none_or(|at| now >= at)
}

/// Whether a chat command is Hypixel's `/tip`.
pub fn is_tip_command(message: &str) -> bool {
    let head = message.trim_start();
    head.get(..5)
        .is_some_and(|h| h.eq_ignore_ascii_case("/tip "))
        || head.eq_ignore_ascii_case("/tip")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    const N: usize = 20_000;

    fn rng() -> StdRng {
        StdRng::seed_from_u64(0x5eed)
    }

    fn median(mut v: Vec<u64>) -> u64 {
        v.sort_unstable();
        v[v.len() / 2]
    }

    #[test]
    fn pause_stays_inside_its_floor_and_cap() {
        let mut rng = rng();
        for median_ms in [50, 100, 200, 300, 325, 500, 2_000] {
            let (floor, cap) = pause_bounds_ms(median_ms);
            assert_eq!(floor, 180u64.max(median_ms * 6 / 10));
            assert!(cap >= floor);
            for _ in 0..N {
                let p = pause_ms(&mut rng, median_ms);
                assert!(p >= floor && p <= cap, "{p} outside {floor}..={cap}");
            }
        }
        assert_eq!(pause_bounds_ms(300), (180, 900));
        assert_eq!(pause_bounds_ms(500), (300, 1_500));
        // a median below the floor still gets a sane range
        assert_eq!(pause_bounds_ms(50), (180, 180));
    }

    #[test]
    fn pause_keeps_the_median_and_has_a_human_spread() {
        let mut rng = rng();
        let draws: Vec<u64> = (0..N).map(|_| pause_ms(&mut rng, 500)).collect();
        let m = median(draws.clone());
        assert!((480..=520).contains(&m), "median {m}");
        let mean = draws.iter().sum::<u64>() as f64 / N as f64;
        let var = draws
            .iter()
            .map(|&d| (d as f64 - mean).powi(2))
            .sum::<f64>()
            / N as f64;
        let cv = var.sqrt() / mean;
        assert!((0.2..=0.4).contains(&cv), "cv {cv}");
        // right-skewed: the slow tail is longer than the fast one
        let mut sorted = draws;
        sorted.sort_unstable();
        let p10 = sorted[N / 10];
        let p90 = sorted[N * 9 / 10];
        assert!(p90 - m > m - p10, "p10 {p10} p50 {m} p90 {p90}");
    }

    #[test]
    fn hesitation_is_rare_and_bounded() {
        let mut rng = rng();
        let hits: Vec<u64> = (0..N).filter_map(|_| hesitation_ms(&mut rng)).collect();
        let rate = hits.len() as f64 / N as f64;
        assert!((0.03..=0.05).contains(&rate), "rate {rate}");
        assert!(hits.iter().all(|h| (800..=2_500).contains(h)));
    }

    #[test]
    fn bed_room_keeps_the_lead_and_the_cap() {
        // typical bed flip: 2.93 s before purchaseAt
        assert_eq!(bed_view_room_ms(2_930), 1_730);
        assert_eq!(bed_view_room_ms(3_200), 2_000);
        assert_eq!(bed_view_room_ms(60_000), 2_000);
        assert_eq!(bed_view_room_ms(1_200), 0);
        assert_eq!(bed_view_room_ms(1_000), 0);
        assert_eq!(bed_view_room_ms(0), 0);
        // non-bed flips: purchaseAt is in the past
        assert_eq!(bed_view_room_ms(-12_000), 0);
        assert_eq!(bed_view_room_ms(i64::MIN), 0);
        assert_eq!(bed_view_room_ms(i64::MAX), 2_000);
    }

    #[test]
    fn bed_delay_never_eats_into_the_lead() {
        let mut rng = rng();
        assert_eq!(bed_view_delay(&mut rng, None), None);
        for ahead in [-20_000, -1, 0, 184, 1_000, 1_200, 25_001, i64::MAX] {
            assert_eq!(bed_view_delay(&mut rng, Some(ahead)), None, "{ahead}");
        }
        for ahead in [1_300i64, 2_000, 2_930, 2_957, 5_000, 25_000] {
            for _ in 0..2_000 {
                let d = bed_view_delay(&mut rng, Some(ahead)).unwrap().as_millis() as i64;
                assert!(d <= 2_000, "{d}");
                assert!(ahead - d >= 1_200, "{ahead} - {d}");
            }
        }
    }

    #[test]
    fn bed_delay_centres_on_0_9_s() {
        let mut rng = rng();
        let draws: Vec<u64> = (0..N)
            .map(|_| bed_view_delay(&mut rng, Some(2_930)).unwrap().as_millis() as u64)
            .collect();
        let m = median(draws.clone());
        assert!((860..=940).contains(&m), "median {m}");
        // sigma 0.35 puts ~3% above the 1.73 s room; those are capped
        let capped = draws.iter().filter(|&&d| d == 1_730).count() as f64 / N as f64;
        assert!((0.02..=0.06).contains(&capped), "capped {capped}");
    }

    #[test]
    fn typing_takes_a_base_plus_a_key_per_character() {
        let mut rng = rng();
        assert_eq!(typing_ms(&mut rng, 0), 500);
        for chars in 1..=8 {
            let lo = 500 + 110 * chars as u64;
            let hi = (500 + 220 * chars as u64).min(2_500);
            for _ in 0..2_000 {
                let t = typing_ms(&mut rng, chars);
                assert!(t >= lo.min(2_500) && t <= hi, "{chars} chars: {t}");
            }
        }
        // a 9-digit price can reach the cap, never pass it
        for _ in 0..2_000 {
            assert!(typing_ms(&mut rng, 9) <= 2_500);
            assert_eq!(typing_ms(&mut rng, 20), 2_500);
        }
        // "24" hours: about 0.8 s
        let m = median((0..N).map(|_| typing_ms(&mut rng, 2)).collect());
        assert!((780..=860).contains(&m), "median {m}");
    }

    #[test]
    fn interval_jitter_stays_in_range_and_varies() {
        let mut rng = rng();
        let base = Duration::from_secs(300);
        let draws: Vec<Duration> = (0..N).map(|_| jitter_interval(&mut rng, base)).collect();
        assert!(draws
            .iter()
            .all(|d| *d >= Duration::from_secs(210) && *d <= Duration::from_secs(450)));
        let distinct: std::collections::HashSet<_> = draws.iter().map(|d| d.as_secs()).collect();
        assert!(distinct.len() > 200);
    }

    #[test]
    fn tips_are_rate_limited() {
        let mut rng = rng();
        for _ in 0..1_000 {
            let gap = tip_gap(&mut rng);
            assert!(gap >= Duration::from_secs(45 * 60) && gap <= Duration::from_secs(90 * 60));
        }
        let now = std::time::Instant::now();
        assert!(tip_allowed(None, now));
        assert!(!tip_allowed(Some(now + Duration::from_secs(1)), now));
        assert!(tip_allowed(Some(now), now));
        assert!(tip_allowed(Some(now - Duration::from_secs(1)), now));
    }

    #[test]
    fn recognises_tip_commands() {
        assert!(is_tip_command("/tip NotPotatoGaming tnt"));
        assert!(is_tip_command("/TIP clsm__ legacy"));
        assert!(is_tip_command("/tip"));
        assert!(!is_tip_command("/tipall"));
        assert!(!is_tip_command("/viewauction abc"));
        assert!(!is_tip_command("tip me"));
        assert!(!is_tip_command("/t"));
    }
}

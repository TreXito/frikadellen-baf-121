//! When to open the auction house to claim: on a sale or expiry signal, not
//! on a blind timer.
//!
//! A 5-minute sweep opens /ah hundreds of times a day and nearly always finds
//! nothing to claim. Every open is a GUI action a
//! watchdog can count. Claims now follow signals:
//!
//! - Hypixel's "[Auction] X bought your …" line and Coflnet's
//!   `CollectAuctions` queue a claim right away (main.rs, as before).
//! - A sale whose "You collected … in an auction" line hasn't shown up 3
//!   minutes after the last claim (the claim was interrupted or timed out)
//!   is claimed again, up to 3 times.
//! - A listing whose end time has passed since the last claim (it expired
//!   and holds a slot until claimed) is claimed 30 seconds after it ended.
//!   End times come from listings the bot made this session and from the
//!   last Manage Auctions snapshot.
//! - One blind sweep every ~45 minutes (jittered by the caller) catches
//!   whatever the signals missed, and the login sweep still runs.

use once_cell::sync::Lazy;
use parking_lot::Mutex;

/// A sale not collected this long after the last claim is claimed again.
pub const SALE_RETRY_MS: i64 = 3 * 60 * 1000;
/// Retries for one batch of uncollected sales before leaving it to the sweep.
pub const MAX_SALE_RETRIES: u32 = 3;
/// Wait after a listing's end before claiming it, so Hypixel has ended it.
pub const EXPIRY_GRACE_MS: i64 = 30 * 1000;
/// Blind sweep interval before jitter.
pub const SWEEP_INTERVAL_SECS: u64 = 45 * 60;

#[derive(Debug, Default)]
struct ClaimState {
    /// Sales announced in chat and not yet collected.
    uncollected_sales: u32,
    /// Claims started while `uncollected_sales` > 0 without one being collected
    /// (the first claim after the sale counts as 1).
    sale_retries: u32,
    /// Unix ms when the last claim cycle started (0 = none this session).
    last_claim_ms: i64,
    /// End times (unix ms) of listings the bot made this session.
    listing_ends: Vec<i64>,
}

static STATE: Lazy<Mutex<ClaimState>> = Lazy::new(Default::default);

/// Why a claim is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimReason {
    UncollectedSale,
    ListingEnded,
    Sweep,
}

impl ClaimReason {
    pub fn describe(self) -> &'static str {
        match self {
            ClaimReason::UncollectedSale => "a sale was announced but not collected yet",
            ClaimReason::ListingEnded => "a listing reached its end time",
            ClaimReason::Sweep => "periodic sweep",
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Hypixel announced a sale ("[Auction] X bought …").
pub fn note_sale() {
    let mut s = STATE.lock();
    s.uncollected_sales = s.uncollected_sales.saturating_add(1);
}

/// A sale was collected ("You collected … in an auction").
pub fn note_collected() {
    let mut s = STATE.lock();
    s.uncollected_sales = s.uncollected_sales.saturating_sub(1);
    s.sale_retries = 0;
}

/// A claim cycle is starting (the bot is about to open the AH for it).
pub fn note_claim_started() {
    let now = now_ms();
    let mut s = STATE.lock();
    s.last_claim_ms = now;
    if s.uncollected_sales > 0 {
        s.sale_retries += 1;
    }
    // Ends before this claim are handled by it.
    s.listing_ends.retain(|end| end + EXPIRY_GRACE_MS > now);
}

/// The bot listed an auction that ends at `end_ms`.
pub fn note_listing(end_ms: i64) {
    let mut s = STATE.lock();
    s.listing_ends
        .retain(|end| *end > end_ms - 7 * 24 * 3_600_000);
    if s.listing_ends.len() < 200 {
        s.listing_ends.push(end_ms);
    }
}

/// Times (unix ms) by which the active listings in a Manage Auctions
/// snapshot have surely ended. Hypixel's lore rounds the time left down to
/// its largest unit ("Ends in: 23h" is 23h00m–23h59m), so one unit is added:
/// a claim fired early would find nothing and hide the real expiry. Later
/// snapshots (every listing, cancel and claim opens Manage Auctions) narrow
/// it down, and listings made this session have their exact end time.
pub fn snapshot_end_times(my_auctions_json: &str) -> Vec<i64> {
    serde_json::from_str::<Vec<serde_json::Value>>(my_auctions_json)
        .unwrap_or_default()
        .iter()
        .filter(|a| a.get("status").and_then(|s| s.as_str()) == Some("active"))
        .filter_map(|a| {
            let end = a.get("ends_at_ms")?.as_i64()?;
            let left = a
                .get("time_remaining_seconds")
                .and_then(|t| t.as_i64())
                .unwrap_or(0);
            let unit_secs = if left >= 86_400 {
                86_400
            } else if left >= 3_600 {
                3_600
            } else if left >= 60 {
                60
            } else {
                0
            };
            Some(end + unit_secs * 1000)
        })
        .collect()
}

fn due(s: &mut ClaimState, now: i64, snapshot_ends: &[i64], sweep_ms: i64) -> Option<ClaimReason> {
    let since_claim = now - s.last_claim_ms;
    if s.uncollected_sales > 0 && since_claim >= SALE_RETRY_MS {
        if s.sale_retries <= MAX_SALE_RETRIES {
            return Some(ClaimReason::UncollectedSale);
        }
        // The first claim and 3 retries didn't collect it: the count is off
        // (a collect line was missed). The sweep takes over.
        s.uncollected_sales = 0;
        s.sale_retries = 0;
    }
    let ended = s
        .listing_ends
        .iter()
        .chain(snapshot_ends.iter())
        .any(|end| *end + EXPIRY_GRACE_MS <= now && *end + EXPIRY_GRACE_MS > s.last_claim_ms);
    if ended {
        return Some(ClaimReason::ListingEnded);
    }
    (since_claim >= sweep_ms).then_some(ClaimReason::Sweep)
}

/// Whether a claim cycle should be queued now. `my_auctions_json` is the last
/// Manage Auctions snapshot, `sweep_secs` the (jittered) blind-sweep interval.
/// The caller queues the claim only when the bot is free; the claim itself
/// calls [`note_claim_started`], so a due claim that can't be queued yet is
/// still due next time.
pub fn claim_due(my_auctions_json: Option<&str>, sweep_secs: u64) -> Option<ClaimReason> {
    let snapshot_ends = my_auctions_json.map(snapshot_end_times).unwrap_or_default();
    let mut s = STATE.lock();
    due(&mut s, now_ms(), &snapshot_ends, sweep_secs as i64 * 1000)
}

/// Minutes since the last claim cycle started (`None` if none this session).
pub fn minutes_since_last_claim() -> Option<i64> {
    let last = STATE.lock().last_claim_ms;
    (last > 0).then(|| (now_ms() - last) / 60_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;

    fn state(last_claim: i64) -> ClaimState {
        ClaimState {
            last_claim_ms: last_claim,
            ..Default::default()
        }
    }

    #[test]
    fn nothing_due_without_a_signal() {
        let mut s = state(1_000 * MIN);
        assert_eq!(due(&mut s, 1_010 * MIN, &[], 45 * MIN), None);
        assert_eq!(
            due(&mut s, 1_045 * MIN, &[], 45 * MIN),
            Some(ClaimReason::Sweep)
        );
    }

    #[test]
    fn uncollected_sale_is_retried_three_times() {
        let mut s = state(1_000 * MIN);
        s.uncollected_sales = 1;
        // The claim queued with the sale itself.
        s.sale_retries = 1;
        // Too soon after the claim that should have collected it.
        assert_eq!(due(&mut s, 1_001 * MIN, &[], 45 * MIN), None);
        for _ in 0..MAX_SALE_RETRIES {
            assert_eq!(
                due(&mut s, 1_004 * MIN, &[], 45 * MIN),
                Some(ClaimReason::UncollectedSale)
            );
            // A due claim that couldn't be queued stays due.
            assert_eq!(
                due(&mut s, 1_004 * MIN, &[], 45 * MIN),
                Some(ClaimReason::UncollectedSale)
            );
            s.sale_retries += 1; // the retry claim started
        }
        // Then the count is dropped and only the sweep remains.
        assert_eq!(due(&mut s, 1_004 * MIN, &[], 45 * MIN), None);
        assert_eq!(s.uncollected_sales, 0);
    }

    #[test]
    fn ended_listing_is_claimed_once() {
        let mut s = state(1_000 * MIN);
        let end = 1_010 * MIN;
        assert_eq!(due(&mut s, 1_010 * MIN, &[end], 45 * MIN), None);
        assert_eq!(
            due(&mut s, 1_011 * MIN, &[end], 45 * MIN),
            Some(ClaimReason::ListingEnded)
        );
        // After a claim started past its end, the same end no longer counts.
        s.last_claim_ms = 1_011 * MIN;
        assert_eq!(due(&mut s, 1_012 * MIN, &[end], 45 * MIN), None);
    }

    #[test]
    fn session_listings_count_too() {
        let mut s = state(1_000 * MIN);
        s.listing_ends.push(1_020 * MIN);
        assert_eq!(
            due(&mut s, 1_021 * MIN, &[], 45 * MIN),
            Some(ClaimReason::ListingEnded)
        );
    }

    #[test]
    fn snapshot_parsing() {
        let json = serde_json::json!([
            {"status": "active", "ends_at_ms": 5, "time_remaining_seconds": 10},
            {"status": "active", "ends_at_ms": 5, "time_remaining_seconds": 82_800},
            {"status": "active", "ends_at_ms": null},
            {"status": "sold", "ends_at_ms": 7}
        ])
        .to_string();
        // "Ends in: 23h" may be 23h59m: one hour is added.
        assert_eq!(snapshot_end_times(&json), vec![5, 5 + 3_600_000]);
        assert!(snapshot_end_times("not json").is_empty());
    }
}

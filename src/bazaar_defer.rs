//! Bazaar recommendations that arrive during the AH flip window wait here
//! instead of being dropped.
//!
//! The window (`bazaar_flips_paused`, about 20 s per Coflnet countdown) keeps
//! the GUI free for AH buys, but it covers about a third of online time, and
//! dropping what arrives in it loses many recommendations. So the latest
//! recommendation per
//! item and side is held, and when the window is over and no AH buy is
//! queued, the ones under [`MAX_AGE`] go back through the normal bazaar path,
//! so every BUY gate (order slots, inventory, live margin and sizing) runs
//! again on the market of that moment. AH stays first: nothing is replayed
//! while the window is on or a buy waits.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use tracing::{debug, info};

use crate::types::BazaarFlipRecommendation;

/// Held recommendations older than this are dropped (Coflnet recommends a
/// live item again within about a minute).
pub const MAX_AGE: Duration = Duration::from_secs(60);
/// Most recommendations held at once; the oldest goes first.
pub const MAX_HELD: usize = 32;

/// Latest recommendation per (item, side), with the time it first arrived.
#[derive(Default)]
pub struct DeferBuffer {
    held: HashMap<(String, bool), (Instant, BazaarFlipRecommendation)>,
}

impl DeferBuffer {
    /// Hold `rec`, received at `at`. A newer one for the same item and side
    /// replaces the older (Coflnet's latest price and amount win).
    pub fn hold(&mut self, rec: BazaarFlipRecommendation, at: Instant) {
        let key = (
            crate::bazaar_ledger::item_key(&rec.item_name),
            rec.effective_is_buy_order(),
        );
        self.held.insert(key, (at, rec));
        while self.held.len() > MAX_HELD {
            let Some(oldest) = self
                .held
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.held.remove(&oldest);
        }
    }

    /// Take everything held: the ones under [`MAX_AGE`] at `now`, sells
    /// first, then oldest first; and how many had expired.
    pub fn take_fresh(
        &mut self,
        now: Instant,
    ) -> (Vec<(Instant, BazaarFlipRecommendation)>, usize) {
        let all: Vec<_> = self.held.drain().map(|(_, v)| v).collect();
        let total = all.len();
        let mut fresh: Vec<_> = all
            .into_iter()
            .filter(|(t, _)| now.saturating_duration_since(*t) < MAX_AGE)
            .collect();
        fresh.sort_by_key(|(t, r)| (r.effective_is_buy_order(), *t));
        let expired = total - fresh.len();
        (fresh, expired)
    }

    pub fn len(&self) -> usize {
        self.held.len()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }
}

static BUFFER: Lazy<Mutex<DeferBuffer>> = Lazy::new(|| Mutex::new(DeferBuffer::default()));

/// Hold a recommendation that arrived during the AH flip window. `at` is when
/// it first arrived (a replayed one that meets a new window keeps its age).
pub fn hold(rec: BazaarFlipRecommendation, at: Instant) {
    debug!(
        "[BazaarFlips] AH flip window — holding {} {} x{} @ {:.1} until it is over",
        if rec.effective_is_buy_order() {
            "BUY"
        } else {
            "SELL"
        },
        rec.item_name,
        rec.amount,
        rec.price_per_unit
    );
    BUFFER.lock().hold(rec, at);
}

/// Random wait after the window ends before the held recommendations go out
/// (1–4 s), so bazaar work does not start on the exact resume tick.
fn draw_replay_delay() -> Duration {
    use rand::Rng;
    Duration::from_millis(rand::rng().random_range(1_000..=4_000))
}

/// Background loop: twice a second, when `hold_off()` has been false (AH
/// flip window over, no AH buy queued) for a short random wait and something
/// is held, send the fresh recommendations to `tx` (the Coflnet event loop,
/// which runs them through the normal bazaar path). Ends when the receiver is
/// gone.
pub async fn replay_loop(
    tx: tokio::sync::mpsc::UnboundedSender<(Instant, BazaarFlipRecommendation)>,
    hold_off: impl Fn() -> bool,
) {
    // When hold_off() last turned false, and the wait drawn for it.
    let mut clear: Option<(Instant, Duration)> = None;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if hold_off() {
            clear = None;
            continue;
        }
        let (since, wait) = *clear.get_or_insert_with(|| (Instant::now(), draw_replay_delay()));
        if since.elapsed() < wait || BUFFER.lock().is_empty() {
            continue;
        }
        let (fresh, expired) = BUFFER.lock().take_fresh(Instant::now());
        if fresh.is_empty() && expired == 0 {
            continue;
        }
        info!(
            "[BazaarFlips] AH flip window over — placing {} held bazaar recommendation(s){}",
            fresh.len(),
            if expired > 0 {
                format!(", {} older than {} s dropped", expired, MAX_AGE.as_secs())
            } else {
                String::new()
            }
        );
        for item in fresh {
            if tx.send(item).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(name: &str, buy: bool, price: f64) -> BazaarFlipRecommendation {
        BazaarFlipRecommendation {
            item_name: name.to_string(),
            item_tag: None,
            amount: 64,
            price_per_unit: price,
            total_price: None,
            is_buy_order: buy,
            is_sell: None,
        }
    }

    #[test]
    fn latest_per_item_and_side_wins_and_old_ones_expire() {
        let t0 = Instant::now();
        let mut b = DeferBuffer::default();
        b.hold(rec("§aEnchanted Gold", true, 100.0), t0);
        // Same item and side, from the chat path: replaces the first.
        b.hold(
            rec("Enchanted Gold", true, 101.0),
            t0 + Duration::from_secs(5),
        );
        b.hold(
            rec("Enchanted Gold", false, 120.0),
            t0 + Duration::from_secs(6),
        );
        b.hold(rec("Glacite Jewel", true, 5_000.0), t0);
        assert_eq!(b.len(), 3);
        // 62 s after t0: the Glacite Jewel buy (62 s) is too old.
        let (fresh, expired) = b.take_fresh(t0 + Duration::from_secs(62));
        assert_eq!(expired, 1);
        assert_eq!(fresh.len(), 2);
        // Sells first.
        assert!(!fresh[0].1.effective_is_buy_order());
        assert_eq!(fresh[1].1.price_per_unit, 101.0);
        assert_eq!(fresh[1].0, t0 + Duration::from_secs(5));
        assert!(b.is_empty(), "taken");
    }

    #[test]
    fn buffer_is_bounded() {
        let t0 = Instant::now();
        let mut b = DeferBuffer::default();
        for i in 0..(MAX_HELD + 5) {
            b.hold(
                rec(&format!("Item {i}"), true, 1.0),
                t0 + Duration::from_millis(i as u64),
            );
        }
        assert_eq!(b.len(), MAX_HELD);
        let (fresh, _) = b.take_fresh(t0 + Duration::from_secs(1));
        assert!(
            fresh.iter().all(|(_, r)| r.item_name != "Item 0"),
            "oldest dropped"
        );
    }
}

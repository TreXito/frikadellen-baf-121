//! Sell offers that wait for an order slot, or for the rest of their lot.
//!
//! With a full book (21 orders) every sell walks the whole GUI only to be
//! refused, while slots go to offers for tiny partial claims. Two rules prevent
//! that:
//!
//! - **Book full:** a sell waits here until a slot frees; then the most
//!   valuable waiting lot goes first.
//! - **Lot still filling:** a lot worth under [`SMALL_LOT_VALUE`] whose buy
//!   order is still open waits for the rest, at most [`FILLING_HOLD`].
//!
//! Every sell order passes [`intercept`] right before it would run, whoever
//! asked for it. Held lots stay in the inventory, and [`release_loop`] offers
//! them. Nothing is lost for good: an entry goes away only once its offer is up
//! or the item left the inventory; one that fails [`MAX_SENDS`] times goes back
//! to `bazaar_cleanup::inventory_lister`, which also picks lots up again after
//! a restart (as does the login cleanup). Small lots are not held at the
//! stack cap, with little inventory room, in the login cleanup or before a
//! break ([`settle_before_break`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use tracing::{info, warn};

use crate::bazaar_ledger::item_key;
use crate::bazaar_tracker::{BazaarOrderTracker, BAZAAR_ORDER_LIMIT};
use crate::state::CommandQueue;
use crate::types::{CommandPriority, CommandType};

/// A partial lot worth this much gets its own offer at once.
pub const SMALL_LOT_VALUE: f64 = 1_000_000.0;
/// Longest wait for the rest of a lot.
pub const FILLING_HOLD: Duration = Duration::from_secs(600);
/// How long a count of the open orders is trusted without a new look at the
/// orders window (visited every 150 s or so).
const COUNT_MAX_AGE: Duration = Duration::from_secs(600);
/// With the book full by our count for this long and no refusal in that time,
/// one offer is tried anyway, in case the count is wrong.
const PROBE_AFTER: Duration = Duration::from_secs(600);
/// Recommendations older than this are repriced from the market.
const PRICE_MAX_AGE: Duration = Duration::from_secs(90);
/// Pause before the same lot is tried again (an AH buy cut the first try off).
const RETRY_AFTER: Duration = Duration::from_secs(20);
/// Tries per lot before the leftover lister takes over.
const MAX_SENDS: u32 = 5;
/// A held item missing from the inventory is forgotten after this long; a
/// fresh claim or refund can take a moment to show up.
const GONE_AFTER: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldReason {
    BookFull,
    /// Its buy order is still open and the lot is small.
    Filling,
}

#[derive(Clone, Debug)]
struct Held {
    name: String,
    tag: Option<String>,
    price: f64,
    units: u64,
    since: Instant,
    priced_at: Instant,
    /// What it waits for; None = may be offered now.
    reason: Option<HoldReason>,
    full_since: Option<Instant>,
    sends: u32,
    sent_at: Option<Instant>,
}

impl Held {
    fn value(&self) -> f64 {
        self.price * self.units as f64
    }
}

/// The situation of one lot when it is judged.
#[derive(Clone, Copy, Debug, Default)]
struct Lot {
    units: u64,
    /// A buy order for the item is still open and small lots may wait.
    filling: bool,
}

#[derive(Default)]
struct SellHold {
    held: HashMap<String, Held>,
    /// Order slots in use and when that was last seen in game.
    used: Option<(usize, Instant)>,
    refused_at: Option<Instant>,
}

impl SellHold {
    /// Free order slots, None when not known.
    fn free_slots(&self, limit: usize, now: Instant) -> Option<usize> {
        self.used
            .filter(|(_, at)| now.saturating_duration_since(*at) < COUNT_MAX_AGE)
            .map(|(n, _)| limit.saturating_sub(n))
    }

    fn refused(&mut self, limit: usize, now: Instant) {
        self.used = Some((limit, now));
        self.refused_at = Some(now);
    }

    /// Why the lot `key` has to wait, if it has to. Of the free slots, one
    /// each belongs to the more valuable lots waiting for one.
    fn reason(
        &self,
        key: &str,
        lot: Lot,
        price: f64,
        limit: usize,
        now: Instant,
    ) -> Option<HoldReason> {
        let value = price * lot.units as f64;
        let entry = self.held.get(key);
        let ahead = self
            .held
            .iter()
            .filter(|(k, h)| {
                *k != key
                    && h.full_since.is_some()
                    && h.reason != Some(HoldReason::Filling)
                    && h.value() > value
            })
            .count();
        if self
            .free_slots(limit, now)
            .is_some_and(|free| free <= ahead)
        {
            let long = |t: Option<Instant>| {
                t.is_some_and(|t| now.saturating_duration_since(t) >= PROBE_AFTER)
            };
            let probe = ahead == 0
                && long(entry.and_then(|h| h.full_since))
                && (self.refused_at.is_none() || long(self.refused_at));
            if !probe {
                return Some(HoldReason::BookFull);
            }
        }
        let waited = entry.map_or(Duration::ZERO, |h| now.saturating_duration_since(h.since));
        (lot.filling && value < SMALL_LOT_VALUE && waited < FILLING_HOLD)
            .then_some(HoldReason::Filling)
    }

    /// Judge a sell order about to run. Some(reason) = it now waits here (true
    /// when that is news). None = let it run.
    fn offer(
        &mut self,
        name: &str,
        tag: Option<&str>,
        price: f64,
        lot: Lot,
        limit: usize,
        now: Instant,
    ) -> Option<(HoldReason, bool)> {
        let key = item_key(name);
        let reason = self.reason(&key, lot, price, limit, now);
        if reason.is_none() && !self.held.contains_key(&key) {
            return None;
        }
        let h = self.held.entry(key).or_insert_with(|| Held {
            name: name.to_string(),
            tag: None,
            price,
            units: 0,
            since: now,
            priced_at: now,
            reason: None,
            full_since: None,
            sends: 0,
            sent_at: None,
        });
        h.price = price;
        h.priced_at = now;
        h.units = lot.units;
        h.tag = tag.map(str::to_string).or(h.tag.take());
        let news = h.reason != reason;
        Self::set_reason(h, reason, now);
        match reason {
            Some(r) => Some((r, news)),
            None => {
                h.sent_at = Some(now);
                None
            }
        }
    }

    fn set_reason(h: &mut Held, reason: Option<HoldReason>, now: Instant) {
        h.reason = reason;
        if reason == Some(HoldReason::BookFull) {
            h.full_since.get_or_insert(now);
        }
    }

    /// Judge every held lot again (`lots`: key -> situation) and return the
    /// most valuable one that may be offered now, with its age.
    fn next(
        &mut self,
        lots: &HashMap<String, Lot>,
        limit: usize,
        now: Instant,
    ) -> Option<(Held, Duration)> {
        self.held.retain(|k, h| {
            let gone = lots.get(k).is_some_and(|l| l.units == 0)
                && now.saturating_duration_since(h.since) >= GONE_AFTER;
            !gone
        });
        for (k, h) in self.held.iter_mut() {
            if let Some(l) = lots.get(k).filter(|l| l.units > 0) {
                h.units = l.units;
            }
        }
        let reasons: Vec<(String, Option<HoldReason>)> = self
            .held
            .iter()
            .filter_map(|(k, h)| {
                Some((
                    k.clone(),
                    self.reason(k, *lots.get(k)?, h.price, limit, now),
                ))
            })
            .collect();
        for (k, r) in reasons {
            if let Some(h) = self.held.get_mut(&k) {
                Self::set_reason(h, r, now);
            }
        }
        self.held
            .values_mut()
            .filter(|h| {
                h.reason.is_none()
                    && h.units > 0
                    && h.sent_at
                        .is_none_or(|t| now.saturating_duration_since(t) >= RETRY_AFTER)
            })
            .max_by(|a, b| a.value().total_cmp(&b.value()))
            .map(|h| {
                h.sends += 1;
                h.sent_at = Some(now);
                (h.clone(), now.saturating_duration_since(h.since))
            })
    }
}

static STATE: Lazy<Mutex<SellHold>> = Lazy::new(Default::default);
/// Set once [`release_loop`] runs: nothing is held without it.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// [`settle_before_break`] is offering what is held.
static SETTLING: AtomicBool = AtomicBool::new(false);

fn limit() -> usize {
    BAZAAR_ORDER_LIMIT.load(Ordering::Relaxed)
}

// ── Order slots ─────────────────────────────────────────────────────────────

/// The orders window showed `orders` orders. An empty read (window not filled
/// yet) proves nothing.
pub fn note_window(orders: usize) {
    if orders > 0 {
        STATE.lock().used = Some((orders, Instant::now()));
    }
}

/// An order went up; a sell offer's item no longer waits.
pub fn note_placed(item_name: &str, is_buy: bool) {
    let mut s = STATE.lock();
    if let Some((n, _)) = s.used.as_mut() {
        *n += 1;
    }
    if !is_buy {
        s.held.remove(&item_key(item_name));
    }
}

/// An order was cancelled or fully collected.
pub fn note_freed() {
    let mut s = STATE.lock();
    if let Some((n, _)) = s.used.as_mut() {
        *n = n.saturating_sub(1);
    }
}

/// Hypixel refused an order: the book is full, whatever the count said.
pub fn note_refused() {
    STATE.lock().refused(limit(), Instant::now());
}

/// Hold the sell offer that was just refused at the limit.
pub fn hold_refused(item_name: &str, amount: u64, price_per_unit: f64) {
    if !RUNNING.load(Ordering::Relaxed) || item_key(item_name).is_empty() {
        return;
    }
    let lot = Lot {
        units: amount,
        filling: false,
    };
    let mut s = STATE.lock();
    // The refusal may not have been noted yet.
    s.refused(limit(), Instant::now());
    s.offer(
        item_name,
        None,
        price_per_unit,
        lot,
        limit(),
        Instant::now(),
    );
    if let Some(h) = s.held.get_mut(&item_key(item_name)) {
        h.sends = h.sends.saturating_sub(1); // not the lot's fault
    }
}

/// Free order slots by the last look at the orders window, None when unknown.
pub fn free_slots() -> Option<usize> {
    STATE.lock().free_slots(limit(), Instant::now())
}

/// Whether a lot of this item waits here.
pub fn holds(item_name: &str) -> bool {
    STATE.lock().held.contains_key(&item_key(item_name))
}

// ── The gate and the release ────────────────────────────────────────────────

/// Units of an item in the inventory (slots 9..=44). Enchanted books don't
/// carry their bazaar name there; for them what the bot bought and has not on
/// offer counts.
fn units_waiting(
    name: &str,
    tag: Option<&str>,
    inventory: &serde_json::Value,
    tracker: &BazaarOrderTracker,
) -> u64 {
    let key = item_key(name);
    let units: u64 = inventory
        .get("slots")
        .and_then(|s| s.as_array())
        .map(|slots| {
            slots
                .iter()
                .skip(9)
                .take(36)
                .filter(|s| {
                    let text = |k: &str| s.get(k).and_then(|t| t.as_str());
                    text("displayName").is_some_and(|n| item_key(n) == key)
                        || (tag.is_some() && text("tag") == tag)
                })
                .filter_map(|s| s.get("count").and_then(|c| c.as_u64()))
                .sum()
        })
        .unwrap_or(0);
    if units > 0 || crate::bazaar_market::book_list_name(&key).is_none() {
        return units;
    }
    let offered: u64 = tracker
        .get_orders()
        .iter()
        .filter(|o| !o.is_buy_order && item_key(&o.item_name) == key)
        .map(|o| o.amount)
        .sum();
    crate::bazaar_ledger::held_units(name).saturating_sub(offered)
}

fn situation(
    name: &str,
    tag: Option<&str>,
    inventory: &serde_json::Value,
    tracker: &BazaarOrderTracker,
    need_room: bool,
) -> Lot {
    let key = item_key(name);
    Lot {
        units: units_waiting(name, tag, inventory, tracker),
        // "Filled" orders too: their rest is claimed in a moment.
        filling: !need_room
            && !crate::bazaar_cleanup::ignores_ah_window()
            && tracker
                .get_orders()
                .iter()
                .any(|o| o.is_buy_order && item_key(&o.item_name) == key),
    }
}

/// Called with every sell order right before it would open the bazaar. True:
/// it waits here now, don't run it. `need_room`: inventory space matters more
/// than one offer per lot.
pub fn intercept(
    item_name: &str,
    item_tag: Option<&str>,
    price_per_unit: f64,
    inventory_json: Option<&str>,
    tracker: &BazaarOrderTracker,
    need_room: bool,
) -> bool {
    if !RUNNING.load(Ordering::Relaxed) || item_key(item_name).is_empty() {
        return false;
    }
    let Some(inv) = inventory_json.and_then(|j| serde_json::from_str(j).ok()) else {
        return false;
    };
    let lot = situation(item_name, item_tag, &inv, tracker, need_room);
    if lot.units == 0 {
        return false; // already on offer: the bot skips it without a click
    }
    let held = STATE.lock().offer(
        item_name,
        item_tag,
        price_per_unit,
        lot,
        limit(),
        Instant::now(),
    );
    let Some((reason, news)) = held else {
        return false;
    };
    if news {
        info!(
            "[BzHold] Holding the sell offer for {} x{} ({:.2}M): {}",
            item_name.trim(),
            lot.units,
            price_per_unit * lot.units as f64 / 1e6,
            match reason {
                HoldReason::BookFull => "no free order slot, the most valuable lot goes first",
                HoldReason::Filling =>
                    "small part of a lot, its buy order is still filling (10 min at most)",
            }
        );
    }
    true
}

/// The price to ask for: the recommendation while fresh, else the market's.
fn release_price(h: &Held, now: Instant) -> f64 {
    if now.saturating_duration_since(h.priced_at) < PRICE_MAX_AGE {
        return h.price;
    }
    crate::bazaar_pricing::fresh_quote(&h.name, h.tag.as_deref())
        .and_then(|q| crate::bazaar_pricing::market_ceiling(q.best_ask, q.best_bid))
        .unwrap_or(h.price)
}

/// Background loop: every 2 s, with the queue empty and `hold_off()` false (AH
/// flip window over, no pause), offer the most valuable held lot that no
/// longer has to wait. One at a time, so each offer sees the slots the last
/// one left.
pub async fn release_loop(
    queue: CommandQueue,
    tracker: std::sync::Arc<BazaarOrderTracker>,
    inventory: impl Fn() -> Option<String>,
    hold_off: impl Fn() -> bool,
    need_room: impl Fn() -> bool,
) {
    use crate::bazaar_cleanup as cleanup;
    RUNNING.store(true, Ordering::Relaxed);
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let held: Vec<(String, String, Option<String>)> = STATE
            .lock()
            .held
            .iter()
            .map(|(k, h)| (k.clone(), h.name.clone(), h.tag.clone()))
            .collect();
        if held.is_empty()
            || !cleanup::BAZAAR_FLIPS_ON.load(Ordering::Relaxed)
            || cleanup::is_active()
        {
            continue;
        }
        let before_break = cleanup::PRE_BREAK.load(Ordering::Relaxed);
        let wait = if before_break {
            !SETTLING.load(Ordering::Relaxed)
        } else {
            hold_off()
        };
        if wait || !queue.is_empty() {
            continue;
        }
        let Some(inv) =
            inventory().and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok())
        else {
            continue;
        };
        let room = need_room();
        let lots: HashMap<String, Lot> = held
            .into_iter()
            .map(|(k, name, tag)| {
                let lot = situation(&name, tag.as_deref(), &inv, &tracker, room);
                (k, lot)
            })
            .collect();
        let now = Instant::now();
        let next = STATE.lock().next(&lots, limit(), now);
        let Some((h, age)) = next else { continue };
        if h.sends > MAX_SENDS {
            warn!(
                "[BzHold] {} x{} could not be offered in {} tries — left to the leftover lister",
                h.name.trim(),
                h.units,
                MAX_SENDS
            );
            STATE.lock().held.remove(&item_key(&h.name));
            continue;
        }
        let price = release_price(&h, now);
        info!(
            "[BzHold] Offering {} x{} @ {:.1} after {} s ({} more held)",
            h.name.trim(),
            h.units,
            price,
            age.as_secs(),
            lots.len() - 1
        );
        let id = queue.enqueue(
            CommandType::BazaarSellOrder {
                item_name: h.name.clone(),
                item_tag: h.tag.clone(),
                amount: h.units,
                price_per_unit: price,
            },
            CommandPriority::High,
            true,
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while queue.contains_command_id(&id) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
}

/// Before a break: offer what is held while slots are free, small lots
/// included. Offers keep selling while the bot is away. At most `max`.
pub async fn settle_before_break(max: Duration) {
    let pending = || {
        let s = STATE.lock();
        !s.held.is_empty() && s.free_slots(limit(), Instant::now()) != Some(0)
    };
    if !RUNNING.load(Ordering::Relaxed) || !pending() {
        return;
    }
    info!("[BzHold] Offering the held bazaar lots before the break");
    SETTLING.store(true, Ordering::Relaxed);
    let deadline = Instant::now() + max;
    while pending() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    SETTLING.store(false, Ordering::Relaxed);
    let left = STATE.lock().held.len();
    if left > 0 {
        warn!("[BzHold] {} lot(s) stay in the inventory over the break; the login cleanup offers them", left);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 21;

    fn lot(units: u64, filling: bool) -> Lot {
        Lot { units, filling }
    }
    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }
    fn lots(v: &[(&str, Lot)]) -> HashMap<String, Lot> {
        v.iter().map(|(k, l)| (k.to_string(), *l)).collect()
    }

    #[test]
    fn a_full_book_holds_sells_and_the_most_valuable_goes_first() {
        let t0 = Instant::now();
        let mut s = SellHold::default();
        // Nothing known about the slots: as before.
        assert_eq!(
            s.offer("Golden Tooth", None, 189_800.0, lot(3, false), LIMIT, t0),
            None
        );
        assert!(s.held.is_empty());
        s.refused(LIMIT, t0);
        let full = Some((HoldReason::BookFull, true));
        assert_eq!(
            s.offer("Golden Tooth", None, 189_800.0, lot(3, false), LIMIT, t0),
            full
        );
        assert_eq!(
            s.offer(
                "§6Precursor Gear",
                None,
                425_323.0,
                lot(1, false),
                LIMIT,
                t0
            ),
            full
        );
        assert_eq!(
            s.offer(
                "Scorched Power Crystal",
                None,
                674_607.0,
                lot(9, false),
                LIMIT,
                t0
            ),
            full
        );
        // Recommended again: still held, no second log line.
        assert_eq!(
            s.offer("Golden Tooth", None, 189_799.0, lot(3, false), LIMIT, t0),
            Some((HoldReason::BookFull, false))
        );
        let inv = lots(&[
            ("golden tooth", lot(3, false)),
            ("precursor gear", lot(1, false)),
            ("scorched power crystal", lot(9, false)),
        ]);
        assert!(s.next(&inv, LIMIT, t0 + secs(5)).is_none(), "still full");
        // One slot frees: 6.1M before 0.57M and 0.43M, also when a cheaper one
        // is recommended right then.
        s.used = Some((20, t0 + secs(30)));
        let t = t0 + secs(31);
        assert!(s
            .offer("Golden Tooth", None, 189_799.0, lot(3, false), LIMIT, t)
            .is_some());
        assert_eq!(
            s.offer(
                "Scorched Power Crystal",
                None,
                674_607.0,
                lot(9, false),
                LIMIT,
                t
            ),
            None
        );
        let (h, age) = s.next(&inv, LIMIT, t0 + secs(60)).unwrap();
        assert_eq!(
            (h.name.as_str(), h.units, age),
            ("Scorched Power Crystal", 9, secs(60))
        );
        // Not sent twice while the first try runs.
        assert!(s.next(&inv, LIMIT, t0 + secs(62)).is_none());
        // It went up: full again.
        s.held.remove("scorched power crystal");
        s.used = Some((21, t0 + secs(65)));
        assert!(s.next(&inv, LIMIT, t0 + secs(66)).is_none());
        // Two slots: both go, the dearer first.
        s.used = Some((19, t0 + secs(90)));
        assert_eq!(
            s.next(&inv, LIMIT, t0 + secs(91)).unwrap().0.name,
            "Golden Tooth"
        );
        assert_eq!(
            s.next(&inv, LIMIT, t0 + secs(93)).unwrap().0.name,
            "§6Precursor Gear"
        );
    }

    #[test]
    fn a_small_part_of_a_filling_lot_waits_for_the_rest_or_ten_minutes() {
        let t0 = Instant::now();
        let mut s = SellHold {
            used: Some((15, t0)),
            ..Default::default()
        };
        let offer = |s: &mut SellHold, units, filling, at| {
            s.offer(
                "\u{e008} Fine Amethyst Gemstone",
                None,
                30_431.0,
                lot(units, filling),
                LIMIT,
                at,
            )
            .map(|(r, _)| r)
        };
        assert_eq!(offer(&mut s, 2, true, t0), Some(HoldReason::Filling));
        assert_eq!(
            offer(&mut s, 9, true, t0 + secs(300)),
            Some(HoldReason::Filling)
        );
        let key = "fine amethyst gemstone";
        let next =
            |s: &mut SellHold, l, at| s.next(&lots(&[(key, l)]), LIMIT, at).map(|(h, _)| h.units);
        assert_eq!(next(&mut s, lot(9, true), t0 + secs(599)), None);
        // Ten minutes after the first part: sold in one offer.
        let mut late = SellHold {
            used: s.used,
            held: s.held.clone(),
            refused_at: None,
        };
        late.used = Some((15, t0 + secs(500)));
        assert_eq!(next(&mut late, lot(9, true), t0 + secs(600)), Some(9));
        // Sooner when the lot is worth it, or the buy order is done or gone.
        let mut rest = SellHold {
            used: s.used,
            held: s.held.clone(),
            refused_at: None,
        };
        assert_eq!(next(&mut rest, lot(128, true), t0 + secs(310)), Some(128));
        assert_eq!(next(&mut s, lot(9, false), t0 + secs(310)), Some(9));
        // A big part is never held.
        assert_eq!(
            s.offer("Ruby", None, 1_000_000.0, lot(1, true), LIMIT, t0),
            None
        );
    }

    #[test]
    fn held_lots_are_not_stranded() {
        let t0 = Instant::now();
        let mut s = SellHold::default();
        s.refused(LIMIT, t0);
        s.offer("Jaderald", None, 1_142_166.0, lot(2, false), LIMIT, t0);
        let inv = lots(&[("jaderald", lot(2, false))]);
        // The window keeps showing 21 orders (a wrong count): one try after
        // ten minutes without a refusal, and again ten minutes after the next.
        s.used = Some((21, t0 + secs(590)));
        assert!(s.next(&inv, LIMIT, t0 + secs(599)).is_none());
        assert!(s.next(&inv, LIMIT, t0 + secs(600)).is_some());
        assert_eq!(
            s.offer(
                "Jaderald",
                None,
                1_142_166.0,
                lot(2, false),
                LIMIT,
                t0 + secs(601)
            ),
            None
        );
        s.refused(LIMIT, t0 + secs(605));
        s.used = Some((21, t0 + secs(1_190)));
        assert!(s.next(&inv, LIMIT, t0 + secs(1_200)).is_none());
        assert!(s.next(&inv, LIMIT, t0 + secs(1_205)).is_some());
        // No look at the orders window for 10 min: the count no longer blocks.
        let mut blind = SellHold {
            used: s.used,
            held: s.held.clone(),
            refused_at: Some(t0 + secs(1_195)),
        };
        assert!(blind.next(&inv, LIMIT, t0 + secs(1_795)).is_some());
        // Sold or listed by other means: forgotten.
        assert!(s
            .next(
                &lots(&[("jaderald", lot(0, false))]),
                LIMIT,
                t0 + secs(1_300)
            )
            .is_none());
        assert!(s.held.is_empty());
    }

    #[test]
    fn inventory_units_count_by_name_or_id() {
        let mut slots = vec![serde_json::Value::Null; 45];
        slots[9] = serde_json::json!({"tag":"FINE_AMETHYST_GEM","count":2,"displayName":"\u{e008} Fine Amethyst Gemstone"});
        slots[12] =
            serde_json::json!({"tag":"FINE_AMETHYST_GEM","count":64,"displayName":"odd name"});
        slots[5] = serde_json::json!({"tag":"FINE_AMETHYST_GEM","count":7}); // armor
        let inv = serde_json::json!({ "slots": slots });
        let tracker = BazaarOrderTracker::new_in_memory();
        let units = |name, tag| units_waiting(name, tag, &inv, &tracker);
        assert_eq!(units("Fine Amethyst Gemstone", None), 2);
        assert_eq!(
            units("Fine Amethyst Gemstone", Some("FINE_AMETHYST_GEM")),
            66
        );
        assert_eq!(units("Golden Tooth", None), 0);
        tracker.add_order("Fine Amethyst Gemstone".into(), 128, 27_326.0, true);
        assert!(situation("Fine Amethyst Gemstone", None, &inv, &tracker, false).filling);
        assert!(
            !situation("Fine Amethyst Gemstone", None, &inv, &tracker, true).filling,
            "room is short"
        );
        assert!(!situation("Golden Tooth", None, &inv, &tracker, false).filling);
    }
}

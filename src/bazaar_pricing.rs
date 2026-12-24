//! Bazaar repricing rules: when an open order is cancelled for age, when a
//! sell offer is put back lower, and the lowest price a sell offer may have.
//!
//! Used by the order manager (`bot/client.rs`: ManageOrders and the sell
//! command) and meant for the login cleanup (`bazaar_cleanup.rs`), so every
//! sell path follows the same floor. Penny-undercut relists fill far less often
//! than real price cuts, and losses come from holds across offline gaps and
//! from sells under cost. So: buys wait 30 min, sells are relisted only after
//! 30 min and only when the market really moved, never under break-even while
//! the lot is young, never above the best offer, and never instasold.
//!
//! The decisions are pure functions of ages, prices and costs (unit-tested
//! below). Live inputs: `crate::bazaar_market` for the book and
//! `crate::bazaar_ledger` for the cost basis; when either is unknown the rule
//! that needs it is skipped and the old behaviour applies.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use tracing::{info, warn};

use crate::bazaar_market::MarketQuote;

/// Bazaar prices move in 0.1-coin steps.
pub const TICK: f64 = 0.1;
/// Price differences below this are float noise.
const EPS: f64 = 0.05;
/// No order is age-cancelled before it is this old.
pub const MIN_CANCEL_AGE_SECS: u64 = 300;
/// While the oldest held lot is younger than this, a sell offer is never
/// placed under break-even after tax.
pub const BREAK_EVEN_HOLD_SECS: u64 = 2 * 3600;
/// After [`BREAK_EVEN_HOLD_SECS`] the floor allows at most this loss on cost.
pub const MAX_LOSS_AFTER_HOLD: f64 = 0.05;
/// A Coflnet recommendation counts as a market move only this far under our
/// price (a 0.1-coin undercut is not one).
pub const MIN_RECOMMENDATION_DROP: f64 = 0.005;
/// Market-move relists allowed per offer lot; after that only the stale rule.
pub const MAX_MARKET_RELISTS: u32 = 3;
/// A sell offer this old may be relisted even when no move was seen (a lower
/// recommendation may have been missed), still never under the floor and
/// never while it holds the best offer.
pub const SELL_STALE_SECS: u64 = 2 * 3600;
/// Market quotes older than this are ignored (the refresher runs every 60 s
/// but pauses during the AH flip window).
pub const MAX_QUOTE_AGE: Duration = Duration::from_secs(180);
/// A cancelled sell offer that is put back within this long counts as a
/// relist of the same lot.
pub const RELIST_LINK_SECS: u64 = 2 * 3600;

// ── Configuration (set once at startup from the config) ─────────────────────

static BUY_ORDER_MAX_MINUTES: AtomicU64 = AtomicU64::new(30);
static SELL_RELIST_MINUTES: AtomicU64 = AtomicU64::new(30);
static TAX_RATE_BITS: AtomicU64 = AtomicU64::new(1.125f64.to_bits());

/// Apply `bazaar_buy_order_max_minutes`, `bazaar_sell_relist_minutes` and
/// `bazaar_tax_rate` (percent).
pub fn configure(buy_order_max_minutes: u64, sell_relist_minutes: u64, tax_rate_percent: f64) {
    BUY_ORDER_MAX_MINUTES.store(buy_order_max_minutes, Ordering::Relaxed);
    SELL_RELIST_MINUTES.store(sell_relist_minutes, Ordering::Relaxed);
    if tax_rate_percent.is_finite() && (0.0..100.0).contains(&tax_rate_percent) {
        TAX_RATE_BITS.store(tax_rate_percent.to_bits(), Ordering::Relaxed);
    }
}

/// `bazaar_sell_at_market_items` and `bazaar_never_sell_items` as item keys.
static AT_MARKET: Lazy<Mutex<Vec<String>>> = Lazy::new(|| Mutex::new(Vec::new()));
static NEVER_SELL: Lazy<Mutex<Vec<String>>> = Lazy::new(|| Mutex::new(Vec::new()));

/// Apply `bazaar_sell_at_market_items` and `bazaar_never_sell_items`.
pub fn configure_sell_lists(at_market: &[String], never_sell: &[String]) {
    *AT_MARKET.lock() = list_keys(at_market);
    *NEVER_SELL.lock() = list_keys(never_sell);
}

fn list_keys(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|i| crate::bazaar_ledger::item_key(i))
        .filter(|k| !k.is_empty())
        .collect()
}

/// Whether a list (see [`list_keys`]) names the item by name or product id.
fn listed(keys: &[String], name: &str, tag: Option<&str>) -> bool {
    !keys.is_empty()
        && [Some(name), tag]
            .into_iter()
            .flatten()
            .any(|n| keys.contains(&crate::bazaar_ledger::item_key(n)))
}

/// On `bazaar_never_sell_items`: no sell path may offer it.
pub fn never_sell(item_name: &str, item_tag: Option<&str>) -> bool {
    listed(&NEVER_SELL.lock(), item_name, item_tag)
}

/// Configured bazaar sell tax in percent.
pub fn tax_rate_percent() -> f64 {
    f64::from_bits(TAX_RATE_BITS.load(Ordering::Relaxed))
}

/// Unfilled buy orders are cancelled after this many seconds; 0 = never.
pub fn buy_order_max_secs() -> u64 {
    BUY_ORDER_MAX_MINUTES.load(Ordering::Relaxed) * 60
}

/// Sell offers may be relisted on a market move after this many seconds;
/// 0 = only the 2 h stale rule.
pub fn sell_relist_secs() -> u64 {
    SELL_RELIST_MINUTES.load(Ordering::Relaxed) * 60
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn round_tick(p: f64) -> f64 {
    (p * 10.0).round() / 10.0
}

/// Up to the next 0.1 step, so a floor is never undershot by rounding.
fn ceil_tick(p: f64) -> f64 {
    ((p * 10.0) - 1e-6).ceil() / 10.0
}

// ── Floor ───────────────────────────────────────────────────────────────────

/// Lowest price per unit for a sell offer on a lot that cost `avg_cost` per
/// unit and was bought `lot_age_secs` ago: break-even after tax
/// (`avg_cost / (1 − tax)`) for the first [`BREAK_EVEN_HOLD_SECS`], then up to
/// [`MAX_LOSS_AFTER_HOLD`] under cost. Rounded up to the 0.1 step.
pub fn floor_price(avg_cost: f64, lot_age_secs: u64, tax_rate_percent: f64) -> f64 {
    let keep = 1.0 - tax_rate_percent / 100.0;
    let cost = if lot_age_secs < BREAK_EVEN_HOLD_SECS {
        avg_cost
    } else {
        avg_cost * (1.0 - MAX_LOSS_AFTER_HOLD)
    };
    ceil_tick(cost / keep)
}

/// The crash rule: an item that lost its value, for example after an update,
/// can still be sold. When the live best offer is
/// under this share of what the bot paid, no floor applies.
pub const CRASH_ASK_RATIO: f64 = 0.80;

/// Whether the market crashed under the lot's cost: the best offer (a fresh
/// quote, see [`MAX_QUOTE_AGE`]) is more than 20% under `avg_cost`.
pub fn crashed_under_cost(avg_cost: f64, best_ask: Option<f64>) -> bool {
    avg_cost > 0.0 && best_ask.is_some_and(|a| a > 0.0 && a < avg_cost * CRASH_ASK_RATIO)
}

/// [`floor_price`], or None when the market crashed under the cost
/// ([`crashed_under_cost`]): the offer then goes at best ask − 0.1 like any
/// other instead of waiting above a market that is not coming back.
pub fn floor_with_market(
    avg_cost: f64,
    lot_age_secs: u64,
    tax_rate_percent: f64,
    best_ask: Option<f64>,
) -> Option<f64> {
    if crashed_under_cost(avg_cost, best_ask) {
        return None;
    }
    Some(floor_price(avg_cost, lot_age_secs, tax_rate_percent))
}

/// Items whose "crashed" line was logged, and when (one line per item per
/// 10 minutes: the floor is asked for on every order check).
static CRASH_LOGGED: Lazy<Mutex<HashMap<String, std::time::Instant>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// The sell floor for an item from the ledger's cost basis, or None when the
/// cost is unknown (then no floor applies, as before) or the market crashed
/// more than 20% under the cost ([`floor_with_market`]). The lot age is the
/// oldest held lot's; when the ledger knows the cost but not the time, the
/// lot counts as young (break-even floor).
///
/// For every sell path, the login cleanup's re-offers included: offer at
/// `price.max(floor)`, and don't cancel an offer to relist it when the new
/// price would not be lower than the current one after the floor.
///
/// Items on `bazaar_sell_at_market_items` have no floor.
pub fn sell_floor(item_name: &str, tax_rate_percent: f64) -> Option<f64> {
    if listed(&AT_MARKET.lock(), item_name, None) {
        return None;
    }
    let cost = crate::bazaar_ledger::avg_cost(item_name)?;
    if !(cost.is_finite() && cost > 0.0) {
        return None;
    }
    let age = crate::bazaar_ledger::oldest_lot_unix(item_name)
        .map(|t| now_secs().saturating_sub(t))
        .unwrap_or(0);
    let ask = fresh_quote(item_name, None).map(|q| q.best_ask);
    let floor = floor_with_market(cost, age, tax_rate_percent, ask);
    if floor.is_none() {
        let key = crate::bazaar_ledger::item_key(item_name);
        let mut logged = CRASH_LOGGED.lock();
        logged.retain(|_, t| t.elapsed() < Duration::from_secs(600));
        if let std::collections::hash_map::Entry::Vacant(e) = logged.entry(key) {
            e.insert(std::time::Instant::now());
            let ask = ask.unwrap_or(0.0);
            info!(
                "[BzPricing] {} crashed {:.0}% under cost — 5% loss limit lifted (best offer {:.1}, cost {:.1}): selling at the market",
                item_name.trim(),
                (1.0 - ask / cost) * 100.0,
                ask,
                cost
            );
        }
    }
    floor
}

/// [`sell_floor`] with the configured tax rate.
pub fn sell_floor_now(item_name: &str) -> Option<f64> {
    sell_floor(item_name, tax_rate_percent())
}

// ── Market ceiling ──────────────────────────────────────────────────────────

/// Market quote for an item if the market data is fresh (by tag when known).
pub fn fresh_quote(item_name: &str, item_tag: Option<&str>) -> Option<MarketQuote> {
    if crate::bazaar_market::age()? > MAX_QUOTE_AGE {
        return None;
    }
    item_tag
        .and_then(crate::bazaar_market::quote_by_tag)
        .or_else(|| crate::bazaar_market::quote_by_name(item_name))
}

/// Highest price a sell offer should have: one tick under the best offer, or
/// level with it when one tick under would reach the best buy order. None
/// when nobody sells (no reference).
pub fn market_ceiling(best_ask: f64, best_bid: f64) -> Option<f64> {
    if best_ask.is_nan() || best_ask <= 0.0 {
        return None;
    }
    let p = round_tick(best_ask - TICK);
    if best_bid > 0.0 && p <= best_bid + EPS {
        Some(best_ask)
    } else {
        Some(p)
    }
}

/// Price to put a new sell offer up at: the requested (Coflnet / cleanup)
/// price, lowered to the market ceiling when above it (stale-price offers
/// above the market never filled), then raised to the floor. The floor wins:
/// a young lot waits at break-even for the market to come back rather than
/// being sold at a loss (no instasell stop-loss anywhere).
pub fn placement_price(requested: f64, ceiling: Option<f64>, floor: Option<f64>) -> f64 {
    let mut p = requested;
    if let Some(c) = ceiling {
        if p > c + EPS {
            p = c;
        }
    }
    if let Some(f) = floor {
        if p < f - EPS {
            p = f;
        }
    }
    p
}

// ── Age-cancel decisions ────────────────────────────────────────────────────

/// Whether an open buy order is old enough to cancel. Being outbid alone is
/// no reason (relisting a buy only raises our price); a partly filled order
/// is collected and the rest stays open until this age.
pub fn buy_order_cancel_due(age_secs: u64, max_secs: u64) -> bool {
    max_secs > 0 && age_secs >= max_secs.max(MIN_CANCEL_AGE_SECS)
}

/// What is known about one live sell offer when deciding to relist it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SellRelistInput {
    pub age_secs: u64,
    /// Our price per unit.
    pub listed: f64,
    /// Relists of this lot so far.
    pub relists: u32,
    /// Fresh market book, None when unknown.
    pub best_ask: Option<f64>,
    pub best_bid: Option<f64>,
    /// Lowest Coflnet sell recommendation since the offer went up.
    pub lowest_recommendation: Option<f64>,
    /// [`sell_floor`], None when the cost is unknown.
    pub floor: Option<f64>,
    /// [`sell_relist_secs`].
    pub relist_after_secs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelistReason {
    /// The market book shows a lower offer than ours.
    Undercut,
    /// No fresh book; Coflnet recommended ≥ 0.5% under our price.
    LowerRecommendation,
    /// 2 h old with no fresh book: a lower price may have been missed.
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Relist {
    /// Price the offer should come back at (after the floor), None when only
    /// "lower than now, not under the floor" is known (stale, no book).
    pub target: Option<f64>,
    pub reason: RelistReason,
}

/// Whether a live sell offer should be cancelled so it can be put back lower.
///
/// - Nothing before [`SELL_STALE_SECS`] unless the offer is at least
///   `relist_after_secs` old (and that is not 0) and has had fewer than
///   [`MAX_MARKET_RELISTS`] relists.
/// - With a fresh book: only when someone offers lower than us; the new price
///   is best ask − 0.1. Holding the best offer is never a reason to relist,
///   however old (cancelling only loses the place in the queue).
/// - Without one: a Coflnet recommendation ≥ 0.5% under our price, or at
///   [`SELL_STALE_SECS`] the old "lower price may have been missed" cancel.
/// - Never when the floor leaves no room under the current price.
pub fn sell_relist(i: &SellRelistInput) -> Option<Relist> {
    if i.age_secs < MIN_CANCEL_AGE_SECS || i.listed.is_nan() || i.listed <= 0.0 {
        return None;
    }
    let stale = i.age_secs >= SELL_STALE_SECS;
    let market_due = i.relist_after_secs > 0
        && i.age_secs >= i.relist_after_secs
        && i.relists < MAX_MARKET_RELISTS;
    if !stale && !market_due {
        return None;
    }
    let (target, reason) = match i.best_ask.filter(|a| *a > 0.0) {
        Some(ask) => {
            if ask >= i.listed - EPS {
                return None; // we hold (or share) the best offer
            }
            let ceiling = market_ceiling(ask, i.best_bid.unwrap_or(0.0))?;
            (Some(ceiling), RelistReason::Undercut)
        }
        None => match i.lowest_recommendation {
            Some(rec) if rec > 0.0 && rec <= i.listed * (1.0 - MIN_RECOMMENDATION_DROP) => {
                (Some(rec), RelistReason::LowerRecommendation)
            }
            _ if stale => (None, RelistReason::Stale),
            _ => return None,
        },
    };
    // The lowest price the relist could have: the target raised to the floor
    // (stale without a book: just the floor). Nothing lower → keep the offer.
    let lowest = match (target, i.floor) {
        (Some(t), Some(f)) => Some(t.max(f)),
        (t, f) => t.or(f),
    };
    if lowest.is_some_and(|p| p >= i.listed - EPS) {
        return None;
    }
    Some(Relist {
        target: target.and(lowest),
        reason,
    })
}

// ── Live sell offers (persisted) ────────────────────────────────────────────

/// One of our sell offers: what it was listed at and how often this lot has
/// been relisted. Kept next to the executable so a rest-break restart (every
/// break restarts the process) does not forget it.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SellOffer {
    /// Price per unit.
    pub listed: f64,
    /// Lowest Coflnet sell recommendation since the offer went up.
    #[serde(default)]
    pub recommended: Option<f64>,
    pub placed_unix: u64,
    /// Relists of this lot so far (cancel followed by a new offer).
    #[serde(default)]
    pub relists: u32,
    /// Set when the offer was cancelled and its items refunded; the next
    /// offer for the item within [`RELIST_LINK_SECS`] is a relist.
    #[serde(default)]
    pub cancelled_unix: Option<u64>,
}

/// Sell offers keyed by a normalised item name (the caller's key).
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SellBook {
    pub offers: HashMap<String, SellOffer>,
}

impl SellBook {
    /// A sell offer went up. Returns its relist count: one more than the
    /// cancelled offer it replaces, 0 for a new lot.
    pub fn placed(&mut self, key: &str, price_per_unit: f64, now: u64) -> u32 {
        let relists = match self.offers.get(key) {
            Some(prev)
                if prev
                    .cancelled_unix
                    .is_some_and(|c| now.saturating_sub(c) < RELIST_LINK_SECS) =>
            {
                prev.relists + 1
            }
            _ => 0,
        };
        self.offers.insert(
            key.to_string(),
            SellOffer {
                listed: price_per_unit,
                recommended: None,
                placed_unix: now,
                relists,
                cancelled_unix: None,
            },
        );
        relists
    }

    /// Lowest recommendation so far; true when it changed.
    pub fn recommended(&mut self, key: &str, price_per_unit: f64) -> bool {
        match self.offers.get_mut(key) {
            Some(o) if o.cancelled_unix.is_none() => {
                let new = o
                    .recommended
                    .map_or(price_per_unit, |p| p.min(price_per_unit));
                let changed = o.recommended != Some(new);
                o.recommended = Some(new);
                changed
            }
            _ => false,
        }
    }

    /// The offer was cancelled (items refunded). True when it changed.
    pub fn cancelled(&mut self, key: &str, now: u64) -> bool {
        match self.offers.get_mut(key) {
            Some(o) if o.cancelled_unix.is_none() => {
                o.cancelled_unix = Some(now);
                true
            }
            _ => false,
        }
    }

    /// The offer is gone for good (filled and claimed).
    pub fn forget(&mut self, key: &str) -> bool {
        self.offers.remove(key).is_some()
    }

    /// Bring the book in line with the orders window: offers it no longer
    /// shows are dropped (filled and claimed elsewhere), offers it shows that
    /// we have no record of are added at the window's unit price with 0
    /// relists, but only when `placed_hint(key)` knows when we placed one
    /// (bazaar_orders.log; a co-op member's offer has no entry and is left
    /// alone, as before). Cancelled records wait for their relist until
    /// [`RELIST_LINK_SECS`]. True when anything changed.
    pub fn sync_with_window(
        &mut self,
        live: &[(String, f64)],
        now: u64,
        placed_hint: impl Fn(&str) -> Option<u64>,
    ) -> bool {
        let before = self.offers.clone();
        self.offers.retain(|key, o| match o.cancelled_unix {
            Some(c) => now.saturating_sub(c) < RELIST_LINK_SECS,
            None => live.iter().any(|(k, _)| k == key),
        });
        for (key, unit_price) in live {
            if *unit_price <= 0.0 || self.offers.contains_key(key) {
                continue;
            }
            let Some(placed) = placed_hint(key) else {
                continue;
            };
            self.offers.insert(
                key.clone(),
                SellOffer {
                    listed: *unit_price,
                    recommended: None,
                    placed_unix: placed.min(now),
                    relists: 0,
                    cancelled_unix: None,
                },
            );
        }
        self.offers != before
    }
}

fn sell_book_path() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("bazaar_sell_offers.json")))
        .unwrap_or_else(|| std::path::PathBuf::from("bazaar_sell_offers.json"))
}

/// Read a saved book; missing or unreadable files give an empty one.
pub fn load_sell_book(path: &std::path::Path) -> SellBook {
    match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
            warn!(
                "[BazaarPricing] Ignoring unreadable {}: {}",
                path.display(),
                e
            );
            SellBook::default()
        }),
        Err(_) => SellBook::default(),
    }
}

/// Write the book atomically (temp file + rename).
pub fn save_sell_book(path: &std::path::Path, book: &SellBook) -> std::io::Result<()> {
    crate::utils::write_atomic(path, &serde_json::to_vec(book)?, false)
}

static SELL_BOOK: Lazy<Mutex<SellBook>> = Lazy::new(|| {
    if cfg!(test) {
        Mutex::new(SellBook::default())
    } else {
        Mutex::new(load_sell_book(&sell_book_path()))
    }
});

/// Run `f` on the live sell book; saves it when `f` returns true. Tests never
/// touch the file.
pub fn with_sell_book<R>(f: impl FnOnce(&mut SellBook) -> (R, bool)) -> R {
    let mut book = SELL_BOOK.lock();
    let (r, changed) = f(&mut book);
    if changed && !cfg!(test) {
        if let Err(e) = save_sell_book(&sell_book_path(), &book) {
            warn!("[BazaarPricing] Could not save sell offers: {}", e);
        }
    }
    r
}

/// Our live sell offer for a key, if any (not cancelled ones).
pub fn sell_offer(key: &str) -> Option<SellOffer> {
    SELL_BOOK
        .lock()
        .offers
        .get(key)
        .copied()
        .filter(|o| o.cancelled_unix.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAX: f64 = 1.125;

    fn input() -> SellRelistInput {
        SellRelistInput {
            age_secs: 1800,
            listed: 100.0,
            relists: 0,
            best_ask: None,
            best_bid: None,
            lowest_recommendation: None,
            floor: None,
            relist_after_secs: 1800,
        }
    }

    #[test]
    fn sell_lists_match_by_name_or_product_id() {
        let keys = list_keys(&[
            "First Master Star".into(),
            "RECOMBOBULATOR_3000".into(),
            " ".into(),
        ]);
        assert_eq!(keys.len(), 2, "blank entries are dropped");
        assert!(listed(&keys, "§5First Master Star", None));
        assert!(listed(&keys, "Recombobulator 3000", None));
        assert!(listed(&keys, "Enchanted Book", Some("RECOMBOBULATOR_3000")));
        assert!(!listed(
            &keys,
            "Second Master Star",
            Some("SECOND_MASTER_STAR")
        ));
        assert!(!listed(&[], "", None), "an empty list matches nothing");
    }

    #[test]
    fn floor_is_break_even_then_five_percent_under_cost() {
        // 3,001,328.4 cost (Refined Tungsten): break-even after 1.125% tax.
        let f = floor_price(3_001_328.4, 0, TAX);
        assert!(
            f * (1.0 - TAX / 100.0) >= 3_001_328.4,
            "covers the cost: {f}"
        );
        assert!(f - 3_001_328.4 / (1.0 - TAX / 100.0) < 0.1 + 1e-6, "{f}");
        assert_eq!(f, 3_035_477.6);
        assert_eq!(floor_price(100.0, BREAK_EVEN_HOLD_SECS - 1, TAX), 101.2);
        // After 2 h: up to 5% loss.
        assert_eq!(floor_price(100.0, BREAK_EVEN_HOLD_SECS, TAX), 96.1);
        // Already on the 0.1 grid stays.
        assert_eq!(floor_price(98.875, 0, TAX), 100.0);
    }

    #[test]
    fn crash_over_20_percent_under_cost_lifts_the_floor() {
        // Bought at 100: best offer 79.9 is more than 20% under, 80 is not.
        assert!(crashed_under_cost(100.0, Some(79.9)));
        assert!(!crashed_under_cost(100.0, Some(80.0)));
        assert!(!crashed_under_cost(100.0, Some(95.0)));
        // No fresh book (or nobody selling): the floor stays.
        assert!(!crashed_under_cost(100.0, None));
        assert!(!crashed_under_cost(100.0, Some(0.0)));
        assert!(!crashed_under_cost(0.0, Some(10.0)));
        // Young lot: break-even normally, nothing after a crash.
        assert_eq!(floor_with_market(100.0, 0, TAX, Some(95.0)), Some(101.2));
        assert_eq!(floor_with_market(100.0, 0, TAX, None), Some(101.2));
        assert_eq!(floor_with_market(100.0, 0, TAX, Some(70.0)), None);
        // Old lot: at most 5% under cost normally, nothing after a crash.
        assert_eq!(
            floor_with_market(100.0, BREAK_EVEN_HOLD_SECS, TAX, Some(90.0)),
            Some(96.1)
        );
        assert_eq!(
            floor_with_market(100.0, BREAK_EVEN_HOLD_SECS, TAX, Some(60.0)),
            None
        );
        // The offer then goes at best ask − 0.1 like any other.
        let ceiling = market_ceiling(70.0, 60.0);
        let floor = floor_with_market(100.0, 0, TAX, Some(70.0));
        assert_eq!(placement_price(101.2, ceiling, floor), 69.9);
        // ...and a listed offer is relisted down to it.
        let r = sell_relist(&SellRelistInput {
            listed: 101.2,
            best_ask: Some(70.0),
            best_bid: Some(60.0),
            floor,
            ..input()
        });
        assert_eq!(
            r,
            Some(Relist {
                target: Some(69.9),
                reason: RelistReason::Undercut
            })
        );
        // Without the crash the floor keeps it where it is.
        let r = sell_relist(&SellRelistInput {
            listed: 101.2,
            best_ask: Some(90.0),
            best_bid: Some(85.0),
            floor: floor_with_market(100.0, 0, TAX, Some(90.0)),
            ..input()
        });
        assert_eq!(r, None);
    }

    #[test]
    fn unknown_cost_has_no_floor() {
        // The ledger is a stub (None) until its implementation lands.
        assert_eq!(sell_floor("Test Pricing Unknown Item", TAX), None);
    }

    #[test]
    fn ceiling_is_one_tick_under_the_best_offer() {
        assert_eq!(market_ceiling(120.0, 100.0), Some(119.9));
        assert_eq!(
            market_ceiling(100.1, 100.0),
            Some(100.1),
            "no gap: join the ask"
        );
        assert_eq!(market_ceiling(0.0, 100.0), None);
        assert_eq!(market_ceiling(50.0, 0.0), Some(49.9));
    }

    #[test]
    fn placement_never_above_the_ask_and_never_under_the_floor() {
        // Stale Coflnet price above the market: capped.
        assert_eq!(placement_price(24_718.0, Some(18_724.6), None), 18_724.6);
        // Under the ask: kept as is.
        assert_eq!(placement_price(100.0, Some(119.9), None), 100.0);
        // Floor raises it; the floor wins over the ceiling.
        assert_eq!(
            placement_price(2_726_208.3, Some(2_705_557.0), Some(3_035_476.2)),
            3_035_476.2
        );
        assert_eq!(placement_price(100.0, None, Some(90.0)), 100.0);
        // Nothing known: unchanged.
        assert_eq!(placement_price(123.4, None, None), 123.4);
    }

    #[test]
    fn buy_orders_wait_for_the_max_age() {
        assert!(!buy_order_cancel_due(299, 1800));
        assert!(!buy_order_cancel_due(1799, 1800));
        assert!(buy_order_cancel_due(1800, 1800));
        // Never under 5 min, and 0 disables.
        assert!(!buy_order_cancel_due(299, 60));
        assert!(buy_order_cancel_due(300, 60));
        assert!(!buy_order_cancel_due(100_000, 0));
    }

    #[test]
    fn young_offers_are_never_relisted() {
        let i = SellRelistInput {
            age_secs: 1799,
            best_ask: Some(90.0),
            lowest_recommendation: Some(80.0),
            ..input()
        };
        assert_eq!(sell_relist(&i), None);
        // relist minutes 0: only the stale rule.
        let i = SellRelistInput {
            age_secs: 7199,
            relist_after_secs: 0,
            best_ask: Some(90.0),
            ..input()
        };
        assert_eq!(sell_relist(&i), None);
    }

    #[test]
    fn undercut_relists_one_tick_under_the_new_best_offer() {
        let i = SellRelistInput {
            best_ask: Some(95.0),
            best_bid: Some(90.0),
            ..input()
        };
        assert_eq!(
            sell_relist(&i),
            Some(Relist {
                target: Some(94.9),
                reason: RelistReason::Undercut
            })
        );
        // Penny undercut after 30 min still counts (we are not first).
        let i = SellRelistInput {
            best_ask: Some(99.9),
            ..input()
        };
        assert_eq!(sell_relist(&i).unwrap().target, Some(99.8));
    }

    #[test]
    fn holding_the_best_offer_is_never_a_reason_to_relist() {
        for age in [1800, 7200, 100_000] {
            let i = SellRelistInput {
                age_secs: age,
                best_ask: Some(100.0),
                best_bid: Some(90.0),
                lowest_recommendation: Some(50.0),
                ..input()
            };
            assert_eq!(sell_relist(&i), None, "age {age}");
        }
    }

    #[test]
    fn without_a_book_only_a_real_lower_recommendation_counts() {
        // 0.1% lower: a penny undercut, ignored.
        let i = SellRelistInput {
            lowest_recommendation: Some(99.9),
            ..input()
        };
        assert_eq!(sell_relist(&i), None);
        // 0.5% lower: relist at the recommendation.
        let i = SellRelistInput {
            lowest_recommendation: Some(99.5),
            ..input()
        };
        assert_eq!(
            sell_relist(&i),
            Some(Relist {
                target: Some(99.5),
                reason: RelistReason::LowerRecommendation
            })
        );
        // No information at all: wait for the stale age.
        assert_eq!(sell_relist(&input()), None);
        let i = SellRelistInput {
            age_secs: SELL_STALE_SECS,
            ..input()
        };
        assert_eq!(
            sell_relist(&i),
            Some(Relist {
                target: None,
                reason: RelistReason::Stale
            })
        );
    }

    #[test]
    fn floor_blocks_relists_that_cannot_go_lower() {
        // Market fell under break-even: hold instead of chasing.
        let i = SellRelistInput {
            listed: 101.2,
            best_ask: Some(95.0),
            floor: Some(101.2),
            ..input()
        };
        assert_eq!(sell_relist(&i), None);
        // Some room: relist at the floor, not under it.
        let i = SellRelistInput {
            listed: 105.0,
            best_ask: Some(95.0),
            floor: Some(101.2),
            ..input()
        };
        assert_eq!(sell_relist(&i).unwrap().target, Some(101.2));
        // Stale with no book: only if the floor leaves room.
        let i = SellRelistInput {
            age_secs: SELL_STALE_SECS,
            listed: 101.2,
            floor: Some(101.2),
            ..input()
        };
        assert_eq!(sell_relist(&i), None);
        let i = SellRelistInput {
            age_secs: SELL_STALE_SECS,
            listed: 110.0,
            floor: Some(101.2),
            ..input()
        };
        assert_eq!(sell_relist(&i).unwrap().reason, RelistReason::Stale);
    }

    #[test]
    fn after_three_relists_only_the_stale_rule_applies() {
        let i = SellRelistInput {
            relists: MAX_MARKET_RELISTS,
            best_ask: Some(95.0),
            ..input()
        };
        assert_eq!(sell_relist(&i), None);
        let i = SellRelistInput {
            age_secs: SELL_STALE_SECS,
            ..i
        };
        assert_eq!(sell_relist(&i).unwrap().target, Some(94.9));
        // At stale the floor still applies.
        let i = SellRelistInput {
            floor: Some(98.0),
            ..i
        };
        assert_eq!(sell_relist(&i).unwrap().target, Some(98.0));
    }

    #[test]
    fn relists_are_counted_per_lot() {
        let mut b = SellBook::default();
        assert_eq!(b.placed("fish", 100.0, 1_000), 0);
        assert!(b.recommended("fish", 99.0));
        assert!(!b.recommended("fish", 99.5), "higher rec keeps the minimum");
        assert_eq!(b.offers["fish"].recommended, Some(99.0));
        // Cancel + new offer = relist.
        assert!(b.cancelled("fish", 2_000));
        assert!(!b.cancelled("fish", 2_001), "already cancelled");
        assert!(!b.recommended("fish", 1.0), "cancelled offers take no recs");
        assert_eq!(b.placed("fish", 98.0, 2_100), 1);
        assert_eq!(b.offers["fish"].recommended, None);
        b.cancelled("fish", 3_000);
        assert_eq!(b.placed("fish", 97.0, 3_100), 2);
        // Cancelled long ago: a new lot.
        b.cancelled("fish", 4_000);
        assert_eq!(b.placed("fish", 97.0, 4_000 + RELIST_LINK_SECS), 0);
        // Sold out and claimed: a new lot too.
        b.forget("fish");
        assert_eq!(b.placed("fish", 97.0, 20_000), 0);
    }

    #[test]
    fn window_sync_drops_gone_offers_and_adopts_unknown_ones() {
        let mut b = SellBook::default();
        b.placed("gone", 10.0, 100);
        b.placed("kept", 20.0, 100);
        b.placed("refunded", 30.0, 100);
        b.cancelled("refunded", 500);
        let live = vec![
            ("kept".to_string(), 20.0),
            ("adopted".to_string(), 40.0),
            ("co-op".to_string(), 50.0),
            ("no price".to_string(), 0.0),
        ];
        let hint = |k: &str| (k == "adopted" || k == "no price").then_some(900);
        assert!(b.sync_with_window(&live, 1_000, hint));
        assert!(!b.offers.contains_key("gone"));
        assert_eq!(b.offers["kept"].placed_unix, 100);
        assert!(b.offers.contains_key("refunded"), "waits for its relist");
        assert_eq!(b.offers["adopted"].listed, 40.0);
        assert_eq!(b.offers["adopted"].placed_unix, 900);
        assert!(!b.offers.contains_key("co-op"), "never placed by us");
        assert!(!b.offers.contains_key("no price"));
        assert!(!b.sync_with_window(&live, 1_001, hint), "no change");
        // The refunded record expires if nothing was put back.
        b.sync_with_window(&live, 500 + RELIST_LINK_SECS, |_| None);
        assert!(!b.offers.contains_key("refunded"));
    }

    #[test]
    fn sell_book_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!(
            "baf-sellbook-{}-{}",
            std::process::id(),
            now_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bazaar_sell_offers.json");
        assert_eq!(load_sell_book(&path), SellBook::default(), "missing file");
        let mut b = SellBook::default();
        b.placed("fine jasper gemstone", 1_234_567.8, 1_700_000_000);
        b.recommended("fine jasper gemstone", 1_230_000.0);
        b.cancelled("fine jasper gemstone", 1_700_000_100);
        b.placed("fine jasper gemstone", 1_229_999.9, 1_700_000_200);
        save_sell_book(&path, &b).unwrap();
        let loaded = load_sell_book(&path);
        assert_eq!(loaded, b);
        assert_eq!(loaded.offers["fine jasper gemstone"].relists, 1);
        // Garbage gives an empty book rather than a crash.
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(load_sell_book(&path), SellBook::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Tracks active bazaar orders for the web panel.
//!
//! Orders are added on [`BazaarOrderPlaced`] events and removed when
//! [`BazaarOrderCollected`] or [`BazaarOrderCancelled`] events fire.
//!
//! Orders and buy costs are persisted to disk so profit tracking survives
//! across bot restarts.

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, warn};

/// File name for persisted orders (stored next to the executable / in the logs dir).
const ORDERS_FILE: &str = "bazaar_orders.json";
/// File name for persisted buy costs.
const BUY_COSTS_FILE: &str = "bazaar_buy_costs.json";
/// How long (seconds) a user-requested cancellation suppresses an order from
/// being re-added by `reconcile_with_ingame`.  The targeted cancel runs as a
/// `ManageOrders` cycle that first *reads* the Bazaar Orders window (emitting a
/// snapshot that still contains the order, since it hasn't been cancelled yet),
/// then cancels it.  Without suppression that snapshot would re-add the order
/// to the tracker and it would briefly reappear in the web panel.
const CANCEL_SUPPRESS_SECS: u64 = 30;

/// A single tracked bazaar order visible on the web panel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedBazaarOrder {
    pub item_name: String,
    pub amount: u64,
    pub price_per_unit: f64,
    pub is_buy_order: bool,
    /// `"open"` or `"filled"`.
    pub status: String,
    /// Unix timestamp (seconds) when the order was placed.
    pub placed_at: u64,
}

/// Thread-safe tracker for active bazaar orders.
#[derive(Clone)]
pub struct BazaarOrderTracker {
    orders: Arc<RwLock<Vec<TrackedBazaarOrder>>>,
    /// Stores (price_per_unit, amount) for all collected buy orders per item,
    /// so that profit can be computed when the corresponding sell offer is
    /// collected.  Multiple buy orders for the same item are accumulated
    /// (weighted-average PPU) instead of overwriting.
    last_buy_costs: Arc<RwLock<HashMap<String, (f64, u64)>>>,
    /// Per-item profit data from `/cofl bz l` output.
    /// Maps normalized item name → (total_profit, flip_count).
    /// Used as a fallback when local buy-cost tracking has no data for a sell.
    bz_list_profits: Arc<RwLock<HashMap<String, (i64, u32)>>>,
    /// Orders the user just asked to cancel, keyed by (normalized_name, is_buy)
    /// → the instant the cancel was requested.  `reconcile_with_ingame` will not
    /// re-add an order present in this map (within [`CANCEL_SUPPRESS_SECS`]) so a
    /// just-cancelled order does not flicker back into the web panel.
    pending_cancels: Arc<RwLock<HashMap<(String, bool), Instant>>>,
    /// What the last reads of the in-game orders window showed.
    scan: Arc<RwLock<OrderScan>>,
}

/// Result of reading the in-game orders window. Unlike the `"filled"` status,
/// which depends on a chat line and is lost when an order is re-added or ages
/// out, this comes from the window itself.
#[derive(Default)]
struct OrderScan {
    last: Option<Instant>,
    /// Since when every read has shown at least one order waiting to be claimed.
    unclaimed_since: Option<Instant>,
}

/// A filled order still unclaimed after this long means claiming is not working.
const UNCLAIMED_LIMIT_SECS: u64 = 150;
/// Orders window not read for this long: the bot cannot know what is unclaimed.
const SCAN_STALE_SECS: u64 = 300;
/// Longest gap between routine order-window visits; well inside
/// `SCAN_STALE_SECS` so buying never stalls on an old read.
const ORDER_VISIT_SECS: u64 = 150;
/// Inventory slots bazaar buys must leave free for AH flips and claims.
pub const BAZAAR_BUY_MIN_FREE_SLOTS: u8 = 10;
/// Smaller buy orders are skipped. Small orders are a large share of the
/// recommendations and a small share of the profit, for the same menu work.
pub const BAZAAR_BUY_MIN_VALUE: f64 = 250_000.0;

/// The account's bazaar order limit (21, or more with Bazaar Flipper
/// upgrades), updated from Hypixel's "You reached your maximum of N Bazaar
/// orders!" message.
pub static BAZAAR_ORDER_LIMIT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(21);

/// Order slots kept free of new buy orders, so items that were bought can
/// always be listed. Without them, sell offers are refused at the 21-order
/// limit and bought items get stuck in the inventory.
const SELL_RESERVED_SLOTS: usize = 2;

/// Record the limit named in a "You reached your maximum of N Bazaar orders!"
/// chat message.
pub fn note_order_limit_message(message: &str) {
    if let Some(limit) = parse_order_limit(message) {
        BAZAAR_ORDER_LIMIT.store(limit, std::sync::atomic::Ordering::Relaxed);
    }
}

fn parse_order_limit(message: &str) -> Option<usize> {
    message
        .split("maximum of ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse::<usize>().ok())
        .filter(|n| (10..=100).contains(n))
}

impl BazaarOrderTracker {
    pub fn new() -> Self {
        let tracker = Self {
            orders: Arc::new(RwLock::new(Vec::new())),
            last_buy_costs: Arc::new(RwLock::new(HashMap::new())),
            bz_list_profits: Arc::new(RwLock::new(HashMap::new())),
            pending_cancels: Arc::new(RwLock::new(HashMap::new())),
            scan: Arc::new(RwLock::new(OrderScan::default())),
        };
        tracker.load_from_disk();
        tracker
    }

    /// Create a tracker that does NOT load from / save to disk.
    /// Used in unit tests to avoid cross-test interference.
    #[cfg(test)]
    pub fn new_in_memory() -> Self {
        Self {
            orders: Arc::new(RwLock::new(Vec::new())),
            last_buy_costs: Arc::new(RwLock::new(HashMap::new())),
            bz_list_profits: Arc::new(RwLock::new(HashMap::new())),
            pending_cancels: Arc::new(RwLock::new(HashMap::new())),
            scan: Arc::new(RwLock::new(OrderScan::default())),
        }
    }

    /// Mark an order as pending cancellation so `reconcile_with_ingame` does not
    /// re-add it from an in-game snapshot taken before the cancel completes.
    /// Call this right before queueing a ManageOrders cancel for the order.
    pub fn mark_cancelling(&self, item_name: &str, is_buy_order: bool) {
        self.pending_cancels.write().insert(
            (normalize_for_match(item_name), is_buy_order),
            Instant::now(),
        );
    }

    /// Record a newly placed bazaar order.
    pub fn add_order(
        &self,
        item_name: String,
        amount: u64,
        price_per_unit: f64,
        is_buy_order: bool,
    ) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.orders.write().push(TrackedBazaarOrder {
            item_name,
            amount,
            price_per_unit,
            is_buy_order,
            status: "open".to_string(),
            placed_at: now,
        });
        self.save_orders_to_disk();
    }

    /// Mark the most recent matching open order as `"filled"`.
    pub fn mark_filled(&self, item_name: &str, is_buy_order: bool) {
        let mut orders = self.orders.write();
        if let Some(order) = orders.iter_mut().rev().find(|o| {
            o.status == "open"
                && o.is_buy_order == is_buy_order
                && normalize_for_match(&o.item_name) == normalize_for_match(item_name)
        }) {
            order.status = "filled".to_string();
        }
        drop(orders);
        self.save_orders_to_disk();
    }

    /// Remove a cancelled order and return its data. With several orders for
    /// the same item, takes the oldest still-open one (cancels hit stale
    /// orders), else the oldest.
    pub fn remove_order(&self, item_name: &str, is_buy_order: bool) -> Option<TrackedBazaarOrder> {
        self.remove_best_match(item_name, is_buy_order, None, false)
    }

    /// Remove a collected order and return its data. A partial claim
    /// (`amount` under the order's) returns the order but keeps tracking it:
    /// the rest is still open in game and holds an order slot.
    /// With several orders for the same item it prefers one of `amount` units,
    /// then one marked filled, then the oldest. (It used to take the newest, so a claim of
    /// "2x Packmaster Shard bought for 2,077,504 each" picked up a newer
    /// order's 2,000,002 price.)
    pub fn remove_collected_order(
        &self,
        item_name: &str,
        is_buy_order: bool,
        amount: Option<u64>,
    ) -> Option<TrackedBazaarOrder> {
        // A partial claim leaves the rest of the order open: keep it.
        if let Some(claimed) = amount {
            let key = normalize_for_match(item_name);
            let orders = self.orders.read();
            let best = best_match(&orders, &key, is_buy_order, amount, true)
                .and_then(|pos| orders.get(pos))
                .filter(|o| o.status == "open" && claimed < o.amount)
                .cloned();
            drop(orders);
            if best.is_some() {
                return best;
            }
        }
        self.remove_best_match(item_name, is_buy_order, amount, true)
    }

    fn remove_best_match(
        &self,
        item_name: &str,
        is_buy_order: bool,
        amount: Option<u64>,
        prefer_filled: bool,
    ) -> Option<TrackedBazaarOrder> {
        let key = normalize_for_match(item_name);
        let mut orders = self.orders.write();
        let result = best_match(&orders, &key, is_buy_order, amount, prefer_filled)
            .map(|pos| orders.remove(pos));
        drop(orders);
        self.save_orders_to_disk();
        result
    }

    /// Return a snapshot of all tracked orders.
    pub fn get_orders(&self) -> Vec<TrackedBazaarOrder> {
        self.orders.read().clone()
    }

    /// Returns the total number of currently tracked bazaar orders.
    pub fn order_count(&self) -> usize {
        self.orders.read().len()
    }

    /// Remove all tracked orders and persist.  Used on startup to get a clean
    /// view since the in-game ManageOrders cycle will cancel everything.
    pub fn clear_all_orders(&self) -> usize {
        let mut orders = self.orders.write();
        let removed = orders.len();
        // A full clear is also used by the "cancel all" web action, so suppress
        // every cleared order from being re-added by the next reconcile. Capture
        // the keys BEFORE clearing.
        {
            let now = Instant::now();
            let mut pending = self.pending_cancels.write();
            for o in orders.iter() {
                pending.insert((normalize_for_match(&o.item_name), o.is_buy_order), now);
            }
        }
        orders.clear();
        drop(orders);
        self.save_orders_to_disk();
        removed
    }

    /// Returns `true` if at least one tracked order has status `"filled"`.
    /// Used by the periodic ManageOrders timer to skip GUI cycles when there
    /// is nothing to collect.
    pub fn has_filled_orders(&self) -> bool {
        self.orders.read().iter().any(|o| o.status == "filled")
    }

    /// Record a read of the in-game orders window.
    pub fn note_scan(&self, claimable: usize) {
        self.note_scan_at(claimable, Instant::now());
    }

    /// A claim went through, so claiming works: restart the "unclaimed" clock.
    /// Restarted, not cleared, so the visit for what is left stays due. Big
    /// lots fill in pieces and nearly every read shows something claimable;
    /// without this, buying stopped after 150 s of healthy claiming.
    pub fn note_claimed(&self) {
        self.note_claimed_at(Instant::now());
    }

    fn note_claimed_at(&self, now: Instant) {
        let mut scan = self.scan.write();
        if scan.unclaimed_since.is_some() {
            scan.unclaimed_since = Some(now);
        }
    }

    fn note_scan_at(&self, claimable: usize, now: Instant) {
        if claimable == 0 {
            // Nothing in the window is filled, so a "filled" mark is wrong
            // (put on another order of the same item, or already claimed).
            // It would block buying until the order is gone.
            let mut orders = self.orders.write();
            for o in orders.iter_mut().filter(|o| o.status == "filled") {
                o.status = "open".to_string();
            }
            drop(orders);
        }
        let mut scan = self.scan.write();
        scan.last = Some(now);
        scan.unclaimed_since = if claimable == 0 {
            None
        } else {
            scan.unclaimed_since.or(Some(now))
        };
    }

    /// Whether a routine look at the orders window is worth the clicks: an
    /// order is known or seen to be filled, or the window was last read
    /// `ORDER_VISIT_SECS` ago (or never). Visiting after every AH flip window
    /// finds nothing to do about half the time. A
    /// "filled" chat message still queues a visit at once.
    pub fn order_visit_due(&self) -> bool {
        self.order_visit_due_at(Instant::now())
    }

    fn order_visit_due_at(&self, now: Instant) -> bool {
        if self.has_filled_orders() {
            return true;
        }
        let scan = self.scan.read();
        scan.unclaimed_since.is_some()
            || scan
                .last
                .is_none_or(|t| now.saturating_duration_since(t).as_secs() >= ORDER_VISIT_SECS)
    }

    /// Why no new bazaar BUY may be placed right now, if anything blocks it.
    /// Until the orders window has been read once, buying stays blocked.
    pub fn buy_block_reason(&self, empty_slots: u8) -> Option<&'static str> {
        self.buy_block_reason_at(empty_slots, Instant::now())
    }

    fn buy_block_reason_at(&self, empty_slots: u8, now: Instant) -> Option<&'static str> {
        if empty_slots < BAZAAR_BUY_MIN_FREE_SLOTS {
            return Some("too few free inventory slots");
        }
        let limit = BAZAAR_ORDER_LIMIT.load(std::sync::atomic::Ordering::Relaxed);
        if self.order_count() + SELL_RESERVED_SLOTS >= limit {
            return Some("order slots kept free for sell offers");
        }
        let scan = self.scan.read();
        let older = |t: Instant, secs| now.saturating_duration_since(t).as_secs() >= secs;
        if scan.last.is_none_or(|t| older(t, SCAN_STALE_SECS)) {
            return Some("orders window not checked recently");
        }
        if scan
            .unclaimed_since
            .is_some_and(|t| older(t, UNCLAIMED_LIMIT_SECS))
        {
            return Some("a filled order is still unclaimed");
        }
        None
    }

    /// Remove orders older than `max_age_secs` seconds.
    /// Returns the number of stale orders removed.
    pub fn remove_stale_orders(&self, max_age_secs: u64) -> usize {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut orders = self.orders.write();
        let original_len = orders.len();
        orders.retain(|o| now.saturating_sub(o.placed_at) < max_age_secs);
        let removed = original_len - orders.len();
        drop(orders);
        if removed > 0 {
            self.save_orders_to_disk();
        }
        removed
    }

    /// Reconcile the tracker with the orders currently visible in-game.
    ///
    /// `ingame_orders` is the list of `(item_name, is_buy_order, amount, price_per_unit)`
    /// tuples taken from the Bazaar Orders window during a ManageOrders cycle.
    /// Any tracked order whose item+type does **not** appear in this list is
    /// removed so the web panel stays in sync with the actual in-game state.
    ///
    /// Orders visible in-game but NOT yet tracked (e.g. placed before the bot
    /// started, or placed manually) are added as new entries so the web panel
    /// shows all active orders from startup.
    ///
    /// Duplicate same-item orders are handled by counting occurrences: if the
    /// in-game window shows 2 "Coal" buy orders, at most 2 tracked "Coal" buy
    /// orders are kept.
    ///
    /// Returns the number of stale tracker entries removed.
    pub fn reconcile_with_ingame(&self, ingame_orders: &[(String, bool, u64, f64)]) -> usize {
        // Build a count map: (normalized_name, is_buy) → how many in-game.
        let mut ingame_counts: std::collections::HashMap<(String, bool), usize> =
            std::collections::HashMap::new();
        for (name, is_buy, _, _) in ingame_orders {
            *ingame_counts
                .entry((normalize_for_match(name), *is_buy))
                .or_insert(0) += 1;
        }
        let mut orders = self.orders.write();
        let original_len = orders.len();
        // Track how many of each (item, side) we have already kept so we
        // don't exceed the in-game count.
        let mut kept_counts: std::collections::HashMap<(String, bool), usize> =
            std::collections::HashMap::new();
        orders.retain(|o| {
            let key = (normalize_for_match(&o.item_name), o.is_buy_order);
            let allowed = ingame_counts.get(&key).copied().unwrap_or(0);
            let kept = kept_counts.entry(key).or_insert(0);
            if *kept < allowed {
                *kept += 1;
                true
            } else {
                false
            }
        });
        let removed = original_len - orders.len();

        // Add in-game orders that aren't already tracked.
        // Iterate over unique keys to avoid duplicate additions.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut added = 0usize;

        // Prune expired cancel suppressions, then snapshot the still-active set
        // so we don't re-add orders the user just cancelled (the in-game snapshot
        // is taken before the targeted cancel completes).
        let suppressed: std::collections::HashSet<(String, bool)> = {
            let mut pending = self.pending_cancels.write();
            pending.retain(|_, t| t.elapsed().as_secs() < CANCEL_SUPPRESS_SECS);
            pending.keys().cloned().collect()
        };

        // Build a map from (normalized_name, is_buy) → Vec<(amount, price)>
        // so we can pick the correct data for each missing order.
        let mut ingame_data: std::collections::HashMap<(String, bool), Vec<(u64, f64)>> =
            std::collections::HashMap::new();
        for (name, is_buy, amount, price) in ingame_orders {
            ingame_data
                .entry((normalize_for_match(name), *is_buy))
                .or_default()
                .push((*amount, *price));
        }

        for (key, data_entries) in &ingame_data {
            // Skip orders the user just requested to cancel — re-adding them
            // here is what made cancelled orders flicker back in the web panel.
            if suppressed.contains(key) {
                continue;
            }
            let tracked = kept_counts.get(key).copied().unwrap_or(0);
            let needed = data_entries.len();
            for &(amount, price) in data_entries.iter().skip(tracked) {
                // Use title case for the item name from the first matching ingame order
                let display_name = ingame_orders
                    .iter()
                    .find(|(n, b, _, _)| normalize_for_match(n) == key.0 && *b == key.1)
                    .map(|(n, _, _, _)| n.clone())
                    .unwrap_or_else(|| key.0.clone());
                orders.push(TrackedBazaarOrder {
                    item_name: display_name,
                    amount,
                    price_per_unit: price,
                    is_buy_order: key.1,
                    status: "open".to_string(),
                    placed_at: now,
                });
                added += 1;
            }
            *kept_counts.entry(key.clone()).or_insert(0) = needed;
        }

        drop(orders);
        if removed > 0 || added > 0 {
            if added > 0 {
                debug!(
                    "[BazaarTracker] Added {} in-game orders not previously tracked",
                    added
                );
            }
            self.save_orders_to_disk();
        }
        removed
    }

    /// Record a collected buy order's cost so that profit can be computed
    /// when the corresponding sell offer for the same item is collected.
    ///
    /// If a buy cost already exists for this item (e.g. two buy orders filled
    /// before a single sell offer is collected), the amounts are accumulated
    /// and the price-per-unit is recomputed as a weighted average so that the
    /// profit calculation accounts for **all** purchased units, not just the
    /// last batch.
    pub fn record_buy_cost(&self, item_name: &str, price_per_unit: f64, amount: u64) {
        let key = normalize_for_match(item_name);
        let mut costs = self.last_buy_costs.write();
        let entry = costs.entry(key).or_insert((0.0, 0));
        let old_total_cost = entry.0 * entry.1 as f64;
        let new_total_cost = price_per_unit * amount as f64;
        let combined_amount = entry.1 + amount;
        entry.0 = if combined_amount > 0 {
            (old_total_cost + new_total_cost) / combined_amount as f64
        } else {
            0.0
        };
        entry.1 = combined_amount;
        drop(costs);
        self.save_buy_costs_to_disk();
    }

    /// Consume `units` of the stored buy cost for an item and return
    /// (price_per_unit, units taken), None when nothing is stored. Only the
    /// sold units leave the pool, so a partial sell leaves the rest's cost for
    /// the next sell (the whole pool used to go at the first partial sell).
    /// Fallback only: `bazaar_ledger` has the exact FIFO cost.
    pub fn take_buy_cost(&self, item_name: &str, units: u64) -> Option<(f64, u64)> {
        let key = normalize_for_match(item_name);
        let mut costs = self.last_buy_costs.write();
        let (ppu, pooled) = *costs.get(&key)?;
        if pooled == 0 {
            // An empty pool is no cost basis (it would book the proceeds as profit).
            costs.remove(&key);
            return None;
        }
        let taken = units.min(pooled);
        if taken >= pooled {
            costs.remove(&key);
        } else if let Some(entry) = costs.get_mut(&key) {
            entry.1 = pooled - taken;
        }
        drop(costs);
        self.save_buy_costs_to_disk();
        Some((ppu, taken))
    }

    /// Replace the per-item profit map with data parsed from `/cofl bz l`.
    /// Called after collecting all flip lines from a single `/cofl bz l` response.
    pub fn set_bz_list_profits(&self, items: HashMap<String, (i64, u32)>) {
        let normalized: HashMap<String, (i64, u32)> = items
            .into_iter()
            .map(|(k, v)| (normalize_for_match(&k), v))
            .collect();
        *self.bz_list_profits.write() = normalized;
    }

    /// Return the total profit for an item from the latest `/cofl bz l` data.
    /// This is Coflnet's CUMULATIVE profit over all of the item's recent
    /// flips, so it is not the profit of any one sale and must not be reported
    /// as one (it was, and double-counted in the digest).
    pub fn get_bz_list_profit(&self, item_name: &str) -> Option<i64> {
        let key = normalize_for_match(item_name);
        let data = self.bz_list_profits.read();
        data.get(&key).map(|(total, _count)| *total)
    }

    // ── Persistence helpers ──

    fn persistence_dir() -> std::path::PathBuf {
        crate::logging::get_logs_dir()
    }

    fn save_orders_to_disk(&self) {
        #[cfg(test)]
        return;
        #[cfg(not(test))]
        {
            let orders = self.orders.read().clone();
            let path = Self::persistence_dir().join(ORDERS_FILE);
            if let Err(e) = std::fs::create_dir_all(Self::persistence_dir()) {
                warn!("[BazaarTracker] Failed to create persistence dir: {}", e);
                return;
            }
            match serde_json::to_string(&orders) {
                Ok(json) => {
                    if let Err(e) = crate::utils::write_atomic(&path, json.as_bytes(), false) {
                        warn!("[BazaarTracker] Failed to write {}: {}", path.display(), e);
                    }
                }
                Err(e) => warn!("[BazaarTracker] Failed to serialize orders: {}", e),
            }
        }
    }

    fn save_buy_costs_to_disk(&self) {
        #[cfg(test)]
        return;
        #[cfg(not(test))]
        {
            let costs = self.last_buy_costs.read().clone();
            let path = Self::persistence_dir().join(BUY_COSTS_FILE);
            if let Err(e) = std::fs::create_dir_all(Self::persistence_dir()) {
                warn!("[BazaarTracker] Failed to create persistence dir: {}", e);
                return;
            }
            match serde_json::to_string(&costs) {
                Ok(json) => {
                    if let Err(e) = crate::utils::write_atomic(&path, json.as_bytes(), false) {
                        warn!("[BazaarTracker] Failed to write {}: {}", path.display(), e);
                    }
                }
                Err(e) => warn!("[BazaarTracker] Failed to serialize buy costs: {}", e),
            }
        }
    }

    fn load_from_disk(&self) {
        let orders_path = Self::persistence_dir().join(ORDERS_FILE);
        if orders_path.exists() {
            match std::fs::read_to_string(&orders_path) {
                Ok(json) => match serde_json::from_str::<Vec<TrackedBazaarOrder>>(&json) {
                    Ok(orders) => {
                        debug!("[BazaarTracker] Loaded {} orders from disk", orders.len());
                        *self.orders.write() = orders;
                    }
                    Err(e) => warn!(
                        "[BazaarTracker] Failed to parse {}: {}",
                        orders_path.display(),
                        e
                    ),
                },
                Err(e) => warn!(
                    "[BazaarTracker] Failed to read {}: {}",
                    orders_path.display(),
                    e
                ),
            }
        }
        let costs_path = Self::persistence_dir().join(BUY_COSTS_FILE);
        if costs_path.exists() {
            match std::fs::read_to_string(&costs_path) {
                Ok(json) => match serde_json::from_str::<HashMap<String, (f64, u64)>>(&json) {
                    Ok(costs) => {
                        debug!("[BazaarTracker] Loaded {} buy costs from disk", costs.len());
                        *self.last_buy_costs.write() = costs;
                    }
                    Err(e) => warn!(
                        "[BazaarTracker] Failed to parse {}: {}",
                        costs_path.display(),
                        e
                    ),
                },
                Err(e) => warn!(
                    "[BazaarTracker] Failed to read {}: {}",
                    costs_path.display(),
                    e
                ),
            }
        }
    }
}

impl Default for BazaarOrderTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Index of the tracked order a claim or cancel most likely belongs to.
fn best_match(
    orders: &[TrackedBazaarOrder],
    key: &str,
    is_buy_order: bool,
    amount: Option<u64>,
    prefer_filled: bool,
) -> Option<usize> {
    // Lower is better: (amount mismatch, status rank, placed_at, index).
    orders
        .iter()
        .enumerate()
        .filter(|(_, o)| {
            (o.status == "open" || o.status == "filled")
                && o.is_buy_order == is_buy_order
                && normalize_for_match(&o.item_name) == key
        })
        .min_by_key(|(i, o)| {
            let filled = o.status == "filled";
            let status_rank = if filled == prefer_filled { 0 } else { 1 };
            let amount_rank = match amount {
                Some(a) if a != o.amount => 1,
                _ => 0,
            };
            (amount_rank, status_rank, o.placed_at, *i)
        })
        .map(|(i, _)| i)
}

fn normalize_for_match(name: &str) -> String {
    name.to_lowercase().trim().to_string()
}

/// Public wrapper for `normalize_for_match` — used by `ManageOrders` targeted cancel.
pub fn normalize_for_match_pub(name: &str) -> String {
    normalize_for_match(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_and_remove_order() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.add_order("Enchanted Coal Block".into(), 4, 30100.0, false);
        assert_eq!(tracker.get_orders().len(), 1);

        let removed = tracker.remove_order("Enchanted Coal Block", false);
        assert!(removed.is_some());
        assert_eq!(removed.unwrap().amount, 4);
        assert_eq!(tracker.get_orders().len(), 0);
    }

    #[test]
    fn buys_blocked_until_orders_are_read_and_claimed() {
        use std::time::Duration;
        let tracker = BazaarOrderTracker::new_in_memory();
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        assert!(tracker.buy_block_reason_at(36, t0).is_some());
        tracker.note_scan_at(1, t0);
        assert!(tracker.buy_block_reason_at(36, at(100)).is_none());
        // Still unclaimed on a later read: the clock keeps running.
        tracker.note_scan_at(1, at(120));
        assert!(tracker.buy_block_reason_at(36, at(160)).is_some());
        // Claimed: buying resumes.
        tracker.note_scan_at(0, at(180));
        assert!(tracker.buy_block_reason_at(36, at(181)).is_none());
        // No reads any more: stop.
        assert!(tracker.buy_block_reason_at(36, at(480)).is_some());
    }

    #[test]
    fn a_successful_claim_restarts_the_unclaimed_clock() {
        use std::time::Duration;
        let tracker = BazaarOrderTracker::new_in_memory();
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        // Nothing claimable yet: a claim must not start the clock.
        tracker.note_scan_at(0, t0);
        tracker.note_claimed_at(at(1));
        assert!(tracker.buy_block_reason_at(36, at(170)).is_none());
        // A big lot fills in pieces: each read shows more, each claim works.
        tracker.note_scan_at(1, at(180));
        tracker.note_claimed_at(at(300));
        tracker.note_scan_at(1, at(320));
        assert!(tracker.buy_block_reason_at(36, at(400)).is_none());
        // Claims stop working: buying stops too.
        tracker.note_scan_at(1, at(440));
        assert!(tracker.buy_block_reason_at(36, at(460)).is_some());
    }

    #[test]
    fn buys_blocked_when_inventory_is_low() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.note_scan(0);
        assert!(tracker
            .buy_block_reason(BAZAAR_BUY_MIN_FREE_SLOTS)
            .is_none());
        assert!(tracker
            .buy_block_reason(BAZAAR_BUY_MIN_FREE_SLOTS - 1)
            .is_some());
    }

    #[test]
    fn buys_keep_order_slots_free_for_sells() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.note_scan(0);
        let limit = BAZAAR_ORDER_LIMIT.load(std::sync::atomic::Ordering::Relaxed);
        for i in 0..limit - SELL_RESERVED_SLOTS - 1 {
            tracker.add_order(format!("Item {i}"), 1, 1.0, true);
        }
        assert!(tracker.buy_block_reason(30).is_none());
        tracker.add_order("One more".into(), 1, 1.0, false);
        assert_eq!(
            tracker.buy_block_reason(30),
            Some("order slots kept free for sell offers")
        );
    }

    #[test]
    fn order_limit_is_read_from_chat() {
        assert_eq!(
            parse_order_limit("[Bazaar] You reached your maximum of 28 Bazaar orders!"),
            Some(28)
        );
        assert_eq!(
            parse_order_limit("[Bazaar] You reached your maximum of Bazaar orders!"),
            None
        );
    }

    #[test]
    fn order_visits_only_when_something_to_do() {
        use std::time::Duration;
        let tracker = BazaarOrderTracker::new_in_memory();
        let start = Instant::now();
        assert!(tracker.order_visit_due_at(start), "never read yet");
        tracker.note_scan_at(0, start);
        assert!(!tracker.order_visit_due_at(start + Duration::from_secs(60)));
        assert!(tracker.order_visit_due_at(start + Duration::from_secs(ORDER_VISIT_SECS)));
        tracker.note_scan_at(1, start);
        assert!(
            tracker.order_visit_due_at(start + Duration::from_secs(1)),
            "claimable seen"
        );
        tracker.note_scan_at(0, start);
        tracker.add_order("Diamond".into(), 64, 100.0, true);
        tracker.mark_filled("Diamond", true);
        assert!(
            tracker.order_visit_due_at(start + Duration::from_secs(1)),
            "filled in chat"
        );
    }

    #[test]
    fn mark_filled() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.add_order("Diamond".into(), 64, 100.0, true);
        assert!(!tracker.has_filled_orders());
        tracker.mark_filled("Diamond", true);
        assert_eq!(tracker.get_orders()[0].status, "filled");
        assert!(tracker.has_filled_orders());
    }

    #[test]
    fn has_filled_orders_empty() {
        let tracker = BazaarOrderTracker::new_in_memory();
        assert!(!tracker.has_filled_orders());
    }

    #[test]
    fn has_filled_orders_cleared_on_remove() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.add_order("Coal".into(), 10, 500.0, true);
        tracker.mark_filled("Coal", true);
        assert!(tracker.has_filled_orders());
        tracker.remove_order("Coal", true);
        assert!(!tracker.has_filled_orders());
    }

    #[test]
    fn remove_filled_order() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.add_order("Diamond".into(), 64, 100.0, true);
        tracker.mark_filled("Diamond", true);
        let removed = tracker.remove_order("Diamond", true);
        assert!(removed.is_some());
        assert_eq!(tracker.get_orders().len(), 0);
    }

    #[test]
    fn case_insensitive_match() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.add_order("Enchanted Coal Block".into(), 4, 30100.0, false);
        let removed = tracker.remove_order("enchanted coal block", false);
        assert!(removed.is_some());
        assert_eq!(tracker.get_orders().len(), 0);
    }

    #[test]
    fn remove_returns_none_for_missing() {
        let tracker = BazaarOrderTracker::new_in_memory();
        assert!(tracker.remove_order("Nonexistent", true).is_none());
    }

    #[test]
    fn remove_stale_orders() {
        let tracker = BazaarOrderTracker::new_in_memory();
        // Manually insert an order with a very old timestamp
        {
            let mut orders = tracker.orders.write();
            orders.push(TrackedBazaarOrder {
                item_name: "Old Item".into(),
                amount: 10,
                price_per_unit: 100.0,
                is_buy_order: true,
                status: "open".into(),
                placed_at: 1000, // ancient timestamp
            });
        }
        // Also add a fresh order normally
        tracker.add_order("Fresh Item".into(), 5, 200.0, false);

        let removed = tracker.remove_stale_orders(3600); // 1 hour max age
        assert_eq!(removed, 1);
        let remaining = tracker.get_orders();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].item_name, "Fresh Item");
    }

    #[test]
    fn profit_calculation_from_removed_orders() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.add_order("Coal".into(), 10, 500.0, true);
        tracker.add_order("Coal".into(), 10, 600.0, false);

        let buy = tracker.remove_order("Coal", true).unwrap();
        let sell = tracker.remove_order("Coal", false).unwrap();
        let profit =
            (sell.price_per_unit * sell.amount as f64) - (buy.price_per_unit * buy.amount as f64);
        assert_eq!(profit, 1000.0);
    }

    #[test]
    fn record_and_take_buy_cost() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.record_buy_cost("Enchanted Coal Block", 500.0, 10);

        let cost = tracker.take_buy_cost("Enchanted Coal Block", 10);
        assert!(cost.is_some());
        let (ppu, amt) = cost.unwrap();
        assert_eq!(ppu, 500.0);
        assert_eq!(amt, 10);

        // Second take returns None (consumed).
        assert!(tracker.take_buy_cost("Enchanted Coal Block", 10).is_none());
    }

    #[test]
    fn take_buy_cost_case_insensitive() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.record_buy_cost("Enchanted Coal Block", 500.0, 10);
        assert!(tracker.take_buy_cost("enchanted coal block", 10).is_some());
    }

    #[test]
    fn take_buy_cost_returns_none_when_missing() {
        let tracker = BazaarOrderTracker::new_in_memory();
        assert!(tracker.take_buy_cost("Nonexistent", 1).is_none());
    }

    #[test]
    fn sell_profit_from_recorded_buy_cost() {
        let tracker = BazaarOrderTracker::new_in_memory();
        // Simulate buy order collected: 10x Coal @ 500 coins/unit
        tracker.record_buy_cost("Coal", 500.0, 10);
        // Simulate sell offer collected: 10x Coal @ 600 coins/unit
        let sell_ppu = 600.0;
        let sell_amount = 10u64;
        let (buy_ppu, buy_amount) = tracker.take_buy_cost("Coal", sell_amount).unwrap();
        let profit = (sell_ppu * sell_amount as f64) - (buy_ppu * buy_amount as f64);
        assert_eq!(profit, 1000.0);
    }

    #[test]
    fn multiple_buy_orders_accumulate_cost() {
        let tracker = BazaarOrderTracker::new_in_memory();
        // Two buy orders for the same item collected before the sell
        tracker.record_buy_cost("Coal", 500.0, 10);
        tracker.record_buy_cost("Coal", 500.0, 10);
        // Sell 20x Coal @ 600 coins/unit
        let (buy_ppu, buy_amount) = tracker.take_buy_cost("Coal", 20).unwrap();
        assert_eq!(buy_amount, 20);
        assert!((buy_ppu - 500.0).abs() < 0.01);
        let sell_total = 600.0 * 20.0;
        let buy_total = buy_ppu * buy_amount as f64;
        let profit = sell_total - buy_total;
        // Expected: (600*20) - (500*20) = 12000 - 10000 = 2000
        assert_eq!(profit, 2000.0);
    }

    #[test]
    fn multiple_buy_orders_weighted_average() {
        let tracker = BazaarOrderTracker::new_in_memory();
        // Buy 10 @ 500/unit, then 10 @ 510/unit
        tracker.record_buy_cost("Diamond", 500.0, 10);
        tracker.record_buy_cost("Diamond", 510.0, 10);
        let (buy_ppu, buy_amount) = tracker.take_buy_cost("Diamond", 20).unwrap();
        assert_eq!(buy_amount, 20);
        // Weighted avg = (500*10 + 510*10) / 20 = 10100 / 20 = 505
        assert!((buy_ppu - 505.0).abs() < 0.01);
    }

    #[test]
    fn partial_sell_keeps_rest_of_pooled_cost() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.record_buy_cost("vampiric vitality v", 229_000.0, 2);
        assert_eq!(
            tracker.take_buy_cost("Vampiric Vitality V", 1),
            Some((229_000.0, 1))
        );
        // The second unit still has its cost.
        assert_eq!(
            tracker.take_buy_cost("Vampiric Vitality V", 1),
            Some((229_000.0, 1))
        );
        assert!(tracker.take_buy_cost("Vampiric Vitality V", 1).is_none());
        // Selling more than pooled takes what is there.
        tracker.record_buy_cost("Coal", 5.0, 3);
        assert_eq!(tracker.take_buy_cost("Coal", 10), Some((5.0, 3)));
        assert!(tracker.take_buy_cost("Coal", 1).is_none());
    }

    fn push_order(tracker: &BazaarOrderTracker, amount: u64, ppu: f64, status: &str, at: u64) {
        tracker.orders.write().push(TrackedBazaarOrder {
            item_name: "Packmaster Shard".into(),
            amount,
            price_per_unit: ppu,
            is_buy_order: true,
            status: status.into(),
            placed_at: at,
        });
    }

    #[test]
    fn collected_order_prefers_amount_then_filled_then_oldest() {
        let tracker = BazaarOrderTracker::new_in_memory();
        push_order(&tracker, 2, 2_077_504.0, "open", 100);
        push_order(&tracker, 2, 2_000_002.0, "open", 200);
        push_order(&tracker, 4, 1_900_000.0, "filled", 300);
        // Amount 2 matches the two older ones: oldest first, not the newest.
        let o = tracker
            .remove_collected_order("Packmaster Shard", true, Some(2))
            .unwrap();
        assert_eq!(o.price_per_unit, 2_077_504.0);
        // Unknown amount: the one marked filled wins.
        let o = tracker
            .remove_collected_order("packmaster shard", true, None)
            .unwrap();
        assert_eq!(o.price_per_unit, 1_900_000.0);
        let o = tracker
            .remove_collected_order("Packmaster Shard", true, Some(64))
            .unwrap();
        assert_eq!(o.price_per_unit, 2_000_002.0);
        assert_eq!(tracker.order_count(), 0);
        assert!(tracker
            .remove_collected_order("Packmaster Shard", true, None)
            .is_none());
    }

    #[test]
    fn partial_claim_keeps_the_order() {
        let tracker = BazaarOrderTracker::new_in_memory();
        push_order(&tracker, 10, 5.0, "open", 100);
        let o = tracker
            .remove_collected_order("Packmaster Shard", true, Some(4))
            .unwrap();
        assert_eq!((o.amount, o.price_per_unit), (10, 5.0));
        assert_eq!(tracker.order_count(), 1, "6 units are still on order");
        // The rest filled ("Filled 10/10"): gone.
        assert!(tracker
            .remove_collected_order("Packmaster Shard", true, Some(10))
            .is_some());
        assert_eq!(tracker.order_count(), 0);
        // Hypixel said it filled: gone whatever amount the window showed.
        push_order(&tracker, 10, 5.0, "filled", 100);
        tracker.remove_collected_order("Packmaster Shard", true, Some(4));
        assert_eq!(tracker.order_count(), 0);
    }

    #[test]
    fn window_without_claimable_orders_clears_filled_marks() {
        let tracker = BazaarOrderTracker::new_in_memory();
        push_order(&tracker, 10, 5.0, "filled", 100);
        tracker.note_scan(1);
        assert!(tracker.has_filled_orders());
        tracker.note_scan(0);
        assert!(!tracker.has_filled_orders());
        assert_eq!(tracker.order_count(), 1);
    }

    #[test]
    fn cancelled_order_is_oldest_open() {
        let tracker = BazaarOrderTracker::new_in_memory();
        push_order(&tracker, 2, 1.0, "filled", 100);
        push_order(&tracker, 2, 2.0, "open", 200);
        push_order(&tracker, 2, 3.0, "open", 300);
        assert_eq!(
            tracker
                .remove_order("Packmaster Shard", true)
                .map(|o| o.price_per_unit),
            Some(2.0)
        );
    }

    #[test]
    fn reconcile_removes_stale_orders() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.add_order("Coal".into(), 10, 500.0, true);
        tracker.add_order("Diamond".into(), 5, 1000.0, false);
        tracker.add_order("Iron Ingot".into(), 64, 50.0, true);
        assert_eq!(tracker.get_orders().len(), 3);

        // In-game only has Coal BUY and Diamond SELL — Iron Ingot is stale
        let ingame = vec![
            ("Coal".to_string(), true, 10, 500.0),
            ("Diamond".to_string(), false, 5, 1000.0),
        ];
        let removed = tracker.reconcile_with_ingame(&ingame);
        assert_eq!(removed, 1);
        let remaining = tracker.get_orders();
        assert_eq!(remaining.len(), 2);
        assert!(remaining
            .iter()
            .any(|o| o.item_name == "Coal" && o.is_buy_order));
        assert!(remaining
            .iter()
            .any(|o| o.item_name == "Diamond" && !o.is_buy_order));
    }

    #[test]
    fn reconcile_skips_pending_cancel_orders() {
        let tracker = BazaarOrderTracker::new_in_memory();
        // User just cancelled a Coal BUY order via the web panel.
        tracker.mark_cancelling("Coal", true);
        // The ManageOrders snapshot still shows it (cancel not yet processed).
        let ingame = vec![("Coal".to_string(), true, 10, 500.0)];
        tracker.reconcile_with_ingame(&ingame);
        // It must NOT be re-added while the cancel is pending.
        assert_eq!(tracker.get_orders().len(), 0);
    }

    #[test]
    fn reconcile_case_insensitive() {
        let tracker = BazaarOrderTracker::new_in_memory();
        tracker.add_order("Enchanted Coal Block".into(), 4, 30100.0, false);
        let ingame = vec![("enchanted coal block".to_string(), false, 4, 30100.0)];
        let removed = tracker.reconcile_with_ingame(&ingame);
        assert_eq!(removed, 0);
        assert_eq!(tracker.get_orders().len(), 1);
    }

    #[test]
    fn reconcile_duplicate_same_item_orders() {
        let tracker = BazaarOrderTracker::new_in_memory();
        // Tracker has 3 "Coal" buy orders
        tracker.add_order("Coal".into(), 10, 500.0, true);
        tracker.add_order("Coal".into(), 20, 510.0, true);
        tracker.add_order("Coal".into(), 30, 520.0, true);
        assert_eq!(tracker.get_orders().len(), 3);

        // In-game only has 1 "Coal" buy order (2 were cancelled externally)
        let ingame = vec![("Coal".to_string(), true, 10, 500.0)];
        let removed = tracker.reconcile_with_ingame(&ingame);
        assert_eq!(removed, 2);
        assert_eq!(tracker.get_orders().len(), 1);
    }

    #[test]
    fn reconcile_keeps_correct_count_of_duplicates() {
        let tracker = BazaarOrderTracker::new_in_memory();
        // Tracker has 2 "Coal" buy orders and 1 "Diamond" sell order
        tracker.add_order("Coal".into(), 10, 500.0, true);
        tracker.add_order("Coal".into(), 20, 510.0, true);
        tracker.add_order("Diamond".into(), 5, 1000.0, false);
        assert_eq!(tracker.get_orders().len(), 3);

        // In-game has 2 "Coal" buy orders and 1 "Diamond" sell order
        let ingame = vec![
            ("Coal".to_string(), true, 10, 500.0),
            ("Coal".to_string(), true, 20, 510.0),
            ("Diamond".to_string(), false, 5, 1000.0),
        ];
        let removed = tracker.reconcile_with_ingame(&ingame);
        assert_eq!(removed, 0);
        assert_eq!(tracker.get_orders().len(), 3);
    }

    #[test]
    fn reconcile_adds_new_orders_with_correct_data() {
        let tracker = BazaarOrderTracker::new_in_memory();
        // Empty tracker, in-game has 2 orders
        let ingame = vec![
            ("Coal".to_string(), true, 64, 500.0),
            ("Diamond".to_string(), false, 10, 1200.5),
        ];
        let removed = tracker.reconcile_with_ingame(&ingame);
        assert_eq!(removed, 0);
        let orders = tracker.get_orders();
        assert_eq!(orders.len(), 2);

        let coal = orders.iter().find(|o| o.item_name == "Coal").unwrap();
        assert_eq!(coal.amount, 64);
        assert!((coal.price_per_unit - 500.0).abs() < 0.01);
        assert!(coal.is_buy_order);

        let diamond = orders.iter().find(|o| o.item_name == "Diamond").unwrap();
        assert_eq!(diamond.amount, 10);
        assert!((diamond.price_per_unit - 1200.5).abs() < 0.01);
        assert!(!diamond.is_buy_order);
    }

    #[test]
    fn bz_list_profit_single_flip() {
        let tracker = BazaarOrderTracker::new_in_memory();
        let mut items = HashMap::new();
        items.insert("Worm Membrane".to_string(), (100_000i64, 1u32));
        tracker.set_bz_list_profits(items);
        assert_eq!(tracker.get_bz_list_profit("Worm Membrane"), Some(100_000));
    }

    #[test]
    fn bz_list_profit_multiple_flips_returns_total() {
        let tracker = BazaarOrderTracker::new_in_memory();
        let mut items = HashMap::new();
        items.insert("Worm Membrane".to_string(), (741_000i64, 7u32));
        tracker.set_bz_list_profits(items);
        // Returns total profit, not per-flip average
        assert_eq!(tracker.get_bz_list_profit("Worm Membrane"), Some(741_000));
    }

    #[test]
    fn bz_list_profit_case_insensitive() {
        let tracker = BazaarOrderTracker::new_in_memory();
        let mut items = HashMap::new();
        items.insert("Enchanted Coal Block".to_string(), (50_000i64, 2u32));
        tracker.set_bz_list_profits(items);
        assert_eq!(
            tracker.get_bz_list_profit("enchanted coal block"),
            Some(50_000)
        );
    }

    #[test]
    fn bz_list_profit_missing_item() {
        let tracker = BazaarOrderTracker::new_in_memory();
        assert!(tracker.get_bz_list_profit("Nonexistent").is_none());
    }

    #[test]
    fn bz_list_profit_zero_count_still_returns_total() {
        let tracker = BazaarOrderTracker::new_in_memory();
        let mut items = HashMap::new();
        items.insert("Coal".to_string(), (50_000i64, 0u32));
        tracker.set_bz_list_profits(items);
        assert_eq!(tracker.get_bz_list_profit("Coal"), Some(50_000));
    }

    #[test]
    fn bz_list_profits_replaced_on_new_set() {
        let tracker = BazaarOrderTracker::new_in_memory();
        let mut items1 = HashMap::new();
        items1.insert("Coal".to_string(), (10_000i64, 1u32));
        tracker.set_bz_list_profits(items1);
        assert!(tracker.get_bz_list_profit("Coal").is_some());

        // Second set replaces all data
        let mut items2 = HashMap::new();
        items2.insert("Diamond".to_string(), (20_000i64, 2u32));
        tracker.set_bz_list_profits(items2);
        assert!(tracker.get_bz_list_profit("Coal").is_none());
        assert_eq!(tracker.get_bz_list_profit("Diamond"), Some(20_000));
    }
}

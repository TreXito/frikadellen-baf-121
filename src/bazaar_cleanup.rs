//! Login bazaar cleanup.
//!
//! When the bot comes back from a rest break or a night, it first tidies the
//! bazaar and only then starts AH flips:
//!
//! 1. collect every filled order;
//! 2. cancel open orders that are no longer the best price: sell offers someone
//!    undercut, buy orders someone outbid;
//! 3. put the bazaar items now in the inventory back up as sell offers at the
//!    top of the book, as far as free order slots allow;
//! 4. instasell the rest ("Sell Inventory Now").
//!
//! While it runs, AH flips are skipped unless the expected profit is at least
//! `startup_cleanup_huge_flip_profit`; such a flip is bought at once (the
//! purchase jumps the queue) and the cleanup carries on afterwards. Coflnet's
//! own bazaar recommendations are skipped too, so they cannot race the plan.
//!
//! Prices come from Hypixel's public bazaar endpoint. Orders are known only by
//! display name, so names are mapped to product IDs through Coflnet's item list
//! (and its search for enchanted books); inventory items carry their ID already.
//!
//! The cleanup always ends within [`MAX_SECS`], whatever happens, so it can
//! never hold AH flips back for long.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use tracing::{debug, info, warn};

use crate::bazaar_tracker::BazaarOrderTracker;
use crate::state::CommandQueue;
use crate::types::{BazaarOrderTarget, CommandPriority, CommandType};

/// Hard cap on how long AH flips can be held back by the cleanup.
/// The cost of holding flips grows quickly with the time held; a typical
/// cleanup takes about a minute.
pub const MAX_SECS: u64 = 180;
/// Sell offers are priced in 0.1-coin steps.
const TICK: f64 = 0.1;
/// Price differences below this are treated as equal (float noise).
const EPS: f64 = 0.05;
/// "Sell Inventory Now" is skipped when a leftover item would sell instantly
/// for less than this share of its lowest sell offer and lose more than
/// [`INSTASELL_GUARD_LOSS`] coins doing so (thin or manipulated books).
const INSTASELL_GUARD_RATIO: f64 = 0.5;
const INSTASELL_GUARD_LOSS: f64 = 2_000_000.0;

/// Set from the config (`startup_bazaar_cleanup`) at startup and on reload.
pub static ENABLED: AtomicBool = AtomicBool::new(true);
/// Mirror of the live "bazaar flips enabled" switch (main.rs keeps it in sync).
pub static BAZAAR_FLIPS_ON: AtomicBool = AtomicBool::new(false);
/// Set once the startup workflow has finished, i.e. the bot is in SkyBlock.
/// A rest break restarts the process, which resets it.
pub static IN_GAME: AtomicBool = AtomicBool::new(false);
/// Inventory slots of bazaar items at which BUY orders stop and the held
/// stacks are put up for sale sooner (config `bazaar_max_inventory_stacks`). 0 = no cap.
pub static MAX_INVENTORY_STACKS: AtomicUsize = AtomicUsize::new(6);

/// Inventory slots holding bazaar items the bot bought ([`bot_stack_count`]
/// with the ledger), when that is at or above [`MAX_INVENTORY_STACKS`]. None
/// below the cap, with the cap off, without an inventory, or before the
/// bazaar product list has loaded. The user's own items and AH flips that
/// happen to be bazaar products don't count.
pub fn at_stack_cap(inventory_json: Option<&str>) -> Option<usize> {
    let cap = MAX_INVENTORY_STACKS.load(Ordering::Relaxed);
    if cap == 0 {
        return None;
    }
    let stacks = bot_stack_count(
        inventory_json?,
        |t| crate::bazaar_market::quote_by_tag(t).is_some(),
        crate::bazaar_ledger::held_units,
    );
    (stacks >= cap).then_some(stacks)
}
/// The last order pass before a rest break is running: flip intake is off and
/// the process restarts right after it, so this is never cleared.
/// Held sell offers go up at its end (`bazaar_sell_hold`).
pub static PRE_BREAK: AtomicBool = AtomicBool::new(false);
/// Cancels Hypixel confirmed in chat ("[Bazaar] Cancelled! ...") so far.
pub static CANCELS_CONFIRMED: AtomicU64 = AtomicU64::new(0);

/// Whether order management goes on during the AH flip window: the login
/// cleanup and the pre-break pass do.
pub fn ignores_ah_window() -> bool {
    is_active() || PRE_BREAK.load(Ordering::Relaxed)
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static STARTED_AT: AtomicU64 = AtomicU64::new(0);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Mark the cleanup as running. Called by the startup workflow right before it
/// lets flips through, so no ordinary AH flip can slip in between.
pub fn begin() {
    STARTED_AT.store(now_secs(), Ordering::Relaxed);
    ACTIVE.store(true, Ordering::Relaxed);
}

pub fn end() {
    ACTIVE.store(false, Ordering::Relaxed);
}

/// Whether the cleanup is running. Expires by itself after [`MAX_SECS`].
pub fn is_active() -> bool {
    if !ACTIVE.load(Ordering::Relaxed) {
        return false;
    }
    if now_secs().saturating_sub(STARTED_AT.load(Ordering::Relaxed)) > MAX_SECS {
        ACTIVE.store(false, Ordering::Relaxed);
        return false;
    }
    true
}

/// Expected profit of an AH flip the way the other analyses on this bot count
/// it: target minus about 3.5% AH fees, minus the price.
pub fn expected_flip_profit(target: u64, starting_bid: u64) -> i64 {
    (target as f64 * 0.965) as i64 - starting_bid as i64
}

/// Profit from which an AH flip is bought even during the cleanup
/// (`startup_cleanup_huge_flip_profit`, set from the config at startup).
pub static HUGE_FLIP_PROFIT: AtomicU64 = AtomicU64::new(0);

/// Config `bazaar_instasell_leftovers`: may "Sell Inventory Now" be used for
/// bazaar leftovers (cleanup step 4 and the 2-stack inventory watch)? Off by
/// default — the button sells every bazaar-sellable item in the inventory,
/// not just the stacks this module counted.
pub static INSTASELL_LEFTOVERS: AtomicBool = AtomicBool::new(false);

/// Config `bazaar_tax_rate` (percent, f64 bits) for sell floors.
pub static TAX_PERCENT_BITS: AtomicU64 = AtomicU64::new(0x3FF2_0000_0000_0000); // 1.125

fn tax_fraction() -> f64 {
    f64::from_bits(TAX_PERCENT_BITS.load(Ordering::Relaxed)) / 100.0
}

/// Lowest per-unit sell-offer price for an item the bot holds: break-even
/// after tax while its oldest lot is under 2 h old, then up to 5% under cost
/// (the AH rule's max loss). None when the cost isn't known.
pub fn sell_floor(item_name: &str) -> Option<f64> {
    // One floor for every sell path (src/bazaar_pricing.rs).
    crate::bazaar_pricing::sell_floor(item_name, tax_fraction() * 100.0)
}

/// [`allows_ah_flip`] with the configured threshold.
pub fn allows_ah_flip_now(target: u64, starting_bid: u64) -> bool {
    allows_ah_flip(
        target,
        starting_bid,
        HUGE_FLIP_PROFIT.load(Ordering::Relaxed),
    )
}

/// Whether an AH flip may be bought right now.
pub fn allows_ah_flip(target: u64, starting_bid: u64, huge_profit: u64) -> bool {
    // 0 = never hold AH flips (the cleanup's commands are interruptible by
    // buys anyway; holding them only loses flips).
    huge_profit == 0
        || !is_active()
        || expected_flip_profit(target, starting_bid) >= huge_profit as i64
}

// ── Orders window snapshots ─────────────────────────────────────────────────

/// (item name, is buy order, amount, price per unit)
pub type IngameOrder = (String, bool, u64, f64);

struct Snapshot {
    seq: u64,
    orders: Vec<IngameOrder>,
    claimable: usize,
}

static SNAPSHOT: Lazy<Mutex<Snapshot>> = Lazy::new(|| {
    Mutex::new(Snapshot {
        seq: 0,
        orders: Vec::new(),
        claimable: 0,
    })
});

/// Record a read of the in-game orders window (called for every
/// `BazaarOrdersSnapshot` event).
pub fn note_snapshot(orders: &[IngameOrder], claimable: usize) {
    let mut s = SNAPSHOT.lock();
    s.seq += 1;
    s.orders = orders.to_vec();
    s.claimable = claimable;
}

fn snapshot() -> (u64, Vec<IngameOrder>, usize) {
    let s = SNAPSHOT.lock();
    (s.seq, s.orders.clone(), s.claimable)
}

// ── Prices and item IDs ─────────────────────────────────────────────────────

/// Top of the book for one product.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quote {
    /// Highest buy order: what an instasell gets.
    pub best_bid: f64,
    /// Lowest sell offer: what an instabuy pays. 0 when nobody sells.
    pub best_ask: f64,
}

fn http() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("frikadellen-baf")
        .build()
        .ok()
}

/// Hypixel's bazaar, product ID -> top of the book. In Hypixel's naming,
/// `sell_summary` holds the buy orders (highest first) and `buy_summary` the
/// sell offers (lowest first).
pub async fn fetch_quotes(client: &reqwest::Client) -> Option<HashMap<String, Quote>> {
    let v: serde_json::Value = client
        .get("https://api.hypixel.net/v2/skyblock/bazaar")
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let products = v.get("products")?.as_object()?;
    let top = |p: &serde_json::Value, key: &str| {
        p.get(key)
            .and_then(|a| a.get(0))
            .and_then(|o| o.get("pricePerUnit"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0)
    };
    Some(
        products
            .iter()
            .map(|(id, p)| {
                (
                    id.clone(),
                    Quote {
                        best_bid: top(p, "sell_summary"),
                        best_ask: top(p, "buy_summary"),
                    },
                )
            })
            .collect(),
    )
}

/// Lower-case, colour codes and punctuation removed, single spaces.
pub fn norm(name: &str) -> String {
    let mut out = String::new();
    let mut chars = name.chars();
    while let Some(c) = chars.next() {
        if c == '§' {
            chars.next();
            continue;
        }
        if c.is_alphanumeric() || c == ' ' {
            out.extend(c.to_lowercase());
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Coflnet's item list, normalised display name -> tag, bazaar items only.
async fn fetch_bazaar_names(client: &reqwest::Client) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(resp) = client.get("https://sky.coflnet.com/api/items").send().await else {
        return map;
    };
    let Ok(items) = resp.json::<Vec<serde_json::Value>>().await else {
        return map;
    };
    for it in items {
        let flags = it.get("flags").and_then(|f| f.as_str()).unwrap_or("");
        if !flags.contains("BAZAAR") {
            continue;
        }
        if let (Some(name), Some(tag)) = (
            it.get("name").and_then(|n| n.as_str()),
            it.get("tag").and_then(|t| t.as_str()),
        ) {
            map.entry(norm(name)).or_insert_with(|| tag.to_string());
        }
    }
    map
}

/// Coflnet's search, for names the item list lacks (enchanted books such as
/// "Vampiric Vitality V" -> ENCHANTMENT_MANA_VAMPIRE_5). Takes the first hit
/// that is a bazaar product of exactly that name: the search is fuzzy
/// ("Ferocious Vitality V" returned only the level 8 book).
async fn search_tag(
    client: &reqwest::Client,
    name: &str,
    quotes: &HashMap<String, Quote>,
) -> Option<String> {
    let mut url = reqwest::Url::parse("https://sky.coflnet.com/api/item/search").ok()?;
    url.path_segments_mut().ok()?.push(name.trim());
    let hits: Vec<serde_json::Value> = client.get(url).send().await.ok()?.json().await.ok()?;
    hits.iter()
        .filter(|h| {
            h.get("name")
                .and_then(|n| n.as_str())
                .is_some_and(|n| is_search_hit_for(name, n))
        })
        .filter_map(|h| h.get("id").and_then(|i| i.as_str()))
        .find(|id| quotes.contains_key(*id))
        .map(str::to_string)
}

/// Whether a search hit names the item: "legion 1 enchant - bazaar" for
/// "Legion I", else the same name.
fn is_search_hit_for(name: &str, hit: &str) -> bool {
    let hit = norm(hit);
    let hit = hit.strip_suffix(" bazaar").unwrap_or(&hit);
    let key = norm(name);
    hit == key || crate::bazaar_market::book_list_name(&key).is_some_and(|(n, _)| n == hit)
}

// ── Decisions (pure, unit-tested) ───────────────────────────────────────────

fn round_tick(p: f64) -> f64 {
    (p * 10.0).round() / 10.0
}

/// Whether someone else now has the better price than our order.
pub fn is_undercut(is_buy: bool, price: f64, q: &Quote) -> bool {
    if is_buy {
        q.best_bid > price + EPS
    } else {
        q.best_ask > 0.0 && q.best_ask < price - EPS
    }
}

/// Price for a new sell offer: one tick under the lowest offer, or level with
/// it when that offer is our own, never at or under the best buy order (that
/// would just be a worse instasell).
pub fn sell_offer_price(q: &Quote, we_hold_top: bool) -> Option<f64> {
    if q.best_ask <= 0.0 {
        return None;
    }
    let p = if we_hold_top {
        q.best_ask
    } else {
        round_tick(q.best_ask - TICK)
    };
    if q.best_bid > 0.0 && p <= q.best_bid + EPS {
        return None;
    }
    Some(p)
}

/// A stack of one bazaar product in the inventory.
#[derive(Debug, Clone, PartialEq)]
pub struct InvItem {
    pub tag: String,
    pub name: String,
    pub count: u64,
}

/// Bazaar products in the inventory JSON (slots 9..=44), merged per tag.
pub fn bazaar_items_in_inventory(
    inventory_json: &str,
    quotes: &HashMap<String, Quote>,
) -> Vec<InvItem> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(inventory_json) else {
        return Vec::new();
    };
    let Some(slots) = v.get("slots").and_then(|s| s.as_array()) else {
        return Vec::new();
    };
    let mut merged: Vec<InvItem> = Vec::new();
    for slot in slots.iter().skip(9).take(36) {
        let (Some(tag), Some(count)) = (
            slot.get("tag").and_then(|t| t.as_str()),
            slot.get("count").and_then(|c| c.as_u64()),
        ) else {
            continue;
        };
        if !quotes.contains_key(tag) {
            continue;
        }
        let name = slot
            .get("displayName")
            .and_then(|n| n.as_str())
            .map(norm_display)
            .unwrap_or_default();
        if crate::bazaar_pricing::never_sell(&name, Some(tag)) {
            continue;
        }
        match merged.iter_mut().find(|i| i.tag == tag) {
            Some(i) => i.count += count,
            None => merged.push(InvItem {
                tag: tag.to_string(),
                name,
                count,
            }),
        }
    }
    merged
}

/// Display name without colour codes, original case (for the /bz search).
fn norm_display(name: &str) -> String {
    let mut out = String::new();
    let mut chars = name.chars();
    while let Some(c) = chars.next() {
        if c == '§' {
            chars.next();
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// Coins lost by instaselling the whole stack instead of selling at the top.
fn instasell_loss(item: &InvItem, q: &Quote) -> f64 {
    let ask = if q.best_ask > 0.0 {
        q.best_ask
    } else {
        q.best_bid
    };
    (ask - q.best_bid).max(0.0) * item.count as f64
}

/// Which stacks get a sell offer (with its price) and which are instasold.
/// Offers go to the stacks that would lose the most by instaselling.
pub fn plan_sells(
    mut items: Vec<InvItem>,
    quotes: &HashMap<String, Quote>,
    free_slots: usize,
    own_top_sell_tags: &[String],
) -> (Vec<(InvItem, f64)>, Vec<InvItem>) {
    items.sort_by(|a, b| {
        let la = instasell_loss(a, &quotes[&a.tag]);
        let lb = instasell_loss(b, &quotes[&b.tag]);
        lb.partial_cmp(&la).unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut offers = Vec::new();
    let mut insta = Vec::new();
    for it in items {
        let q = quotes[&it.tag];
        let price = sell_offer_price(&q, own_top_sell_tags.contains(&it.tag));
        match price {
            Some(p) if offers.len() < free_slots => offers.push((it, p)),
            _ => insta.push(it),
        }
    }
    (offers, insta)
}

/// Whether "Sell Inventory Now" is reasonable for the leftovers: refused when
/// one of them would sell far under its offer price for a lot of coins.
pub fn instasell_ok(leftover: &[InvItem], quotes: &HashMap<String, Quote>) -> Result<(), String> {
    for it in leftover {
        let q = quotes[&it.tag];
        if q.best_ask > 0.0
            && q.best_bid < INSTASELL_GUARD_RATIO * q.best_ask
            && instasell_loss(it, &q) > INSTASELL_GUARD_LOSS
        {
            return Err(format!(
                "{} x{} would instasell at {:.1} against offers at {:.1}",
                it.name, it.count, q.best_bid, q.best_ask
            ));
        }
    }
    Ok(())
}

/// Number of inventory slots (9..=44) holding a bazaar product.
pub fn bazaar_stack_count(inventory_json: &str, is_product: impl Fn(&str) -> bool) -> usize {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(inventory_json) else {
        return 0;
    };
    v.get("slots")
        .and_then(|s| s.as_array())
        .map(|slots| {
            slots
                .iter()
                .skip(9)
                .take(36)
                .filter_map(|s| s.get("tag").and_then(|t| t.as_str()))
                .filter(|t| is_product(t))
                .count()
        })
        .unwrap_or(0)
}

/// Inventory slots (9..=44) holding bazaar products the bot bought: a slot
/// counts only while the units of its item counted so far are below what the
/// ledger holds (`held_units`, by display name; bought by the bot and not yet
/// sold). So 64 bought units next to 3 stacks of the user's own count as one
/// slot, and items the ledger never saw (the user's, AH flips) not at all.
pub fn bot_stack_count(
    inventory_json: &str,
    is_product: impl Fn(&str) -> bool,
    held_units: impl Fn(&str) -> u64,
) -> usize {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(inventory_json) else {
        return 0;
    };
    let Some(slots) = v.get("slots").and_then(|s| s.as_array()) else {
        return 0;
    };
    // item key -> units of the ledger's not yet matched to a slot
    let mut left: HashMap<String, u64> = HashMap::new();
    let mut stacks = 0;
    for slot in slots.iter().skip(9).take(36) {
        let (Some(tag), Some(name)) = (
            slot.get("tag").and_then(|t| t.as_str()),
            slot.get("displayName").and_then(|n| n.as_str()),
        ) else {
            continue;
        };
        if !is_product(tag) {
            continue;
        }
        let key = crate::bazaar_ledger::item_key(name);
        if key.is_empty() {
            continue;
        }
        let units = left.entry(key).or_insert_with(|| held_units(name));
        if *units == 0 {
            continue;
        }
        let count = slot
            .get("count")
            .and_then(|c| c.as_u64())
            .unwrap_or(1)
            .max(1);
        *units = units.saturating_sub(count);
        stacks += 1;
    }
    stacks
}

// ── Before a break ──────────────────────────────────────────────────────────

/// Longest time for offering held lots before a break (about 4 s each).
const SETTLE_HELD: Duration = Duration::from_secs(30);

/// One last look at the orders window before a rest break: collects what has
/// filled and refreshes the order list the web panel shows during the break.
/// Before a break of 15 min or more it also cancels the BUY orders and looks
/// again whether they are gone. Last, the bazaar lots waiting for a sell offer
/// go up as far as slots allow. At most about 25 + 60 + 30 s; skipped when
/// bazaar flips are off (the bot then never touches the orders window on its
/// own).
pub async fn pre_break_refresh(queue: &CommandQueue, break_secs: u64) {
    if !BAZAAR_FLIPS_ON.load(Ordering::Relaxed) || !IN_GAME.load(Ordering::Relaxed) {
        return;
    }
    info!("[BzCleanup] Refreshing bazaar orders before the break");
    // Without this the queue drops every ManageOrders of a break that starts
    // in the AH flip window (buys reported as cancelled would stay open for the whole break).
    PRE_BREAK.store(true, Ordering::Relaxed);
    let mut seen = visit_orders(queue, Duration::from_secs(25)).await;
    if seen.is_none() {
        warn!("[BzCleanup] Pre-break order refresh got no orders window");
    }
    // Cancel the unfilled BUY orders: a buy that fills while the bot is
    // away means the price fell to it, and losses mostly come from lots held
    // across an offline gap. Sell offers stay up, they
    // keep filling offline. At most 60 s.
    if break_secs < 15 * 60 {
        // Short pause: keep the buy orders.
        crate::bazaar_sell_hold::settle_before_break(SETTLE_HELD).await;
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut cancelled = 0;
    // BUY orders the last read showed, less those cancelled since.
    let mut open = 0;
    for _ in 0..3 {
        let buys = open_buys(&seen);
        open = buys.len();
        if seen.is_some() && buys.is_empty() {
            break;
        }
        for (name, is_buy, amount, price) in buys {
            // A cancel takes up to ~8 s; don't start one that can't finish.
            if left() < Duration::from_secs(8) {
                break;
            }
            info!(
                "[BzCleanup] Cancelling BUY {} x{} @ {:.1} before the break",
                name, amount, price
            );
            let timeout = left().min(Duration::from_secs(20));
            if cancel_order(queue, &name, is_buy, price, timeout).await {
                cancelled += 1;
                open -= 1;
            } else {
                warn!(
                    "[BzCleanup] BUY {} x{} not confirmed as cancelled",
                    name, amount
                );
            }
        }
        if left() < Duration::from_secs(5) {
            break;
        }
        // What the window really shows now; anything left gets another try.
        let again = visit_orders(queue, left().min(Duration::from_secs(20))).await;
        if again.is_some() {
            open = open_buys(&again).len();
            seen = again;
        } else if seen.is_none() {
            break; // no orders window twice: paused, Limbo or a dead queue
        }
    }
    if cancelled > 0 {
        info!(
            "[BzCleanup] {} buy order(s) cancelled before the break",
            cancelled
        );
    }
    if open > 0 {
        warn!(
            "[BzCleanup] {} buy order(s) still open going into the break",
            open
        );
    }
    crate::bazaar_sell_hold::settle_before_break(SETTLE_HELD).await;
}

/// The BUY orders of an orders-window read.
fn open_buys(seen: &Option<(Vec<IngameOrder>, usize)>) -> Vec<IngameOrder> {
    seen.iter()
        .flat_map(|(orders, _)| orders.iter())
        .filter(|o| o.1)
        .cloned()
        .collect()
}

// ── Inventory watch ─────────────────────────────────────────────────────────

/// Background loop: when more than [`MAX_INVENTORY_STACKS`] inventory slots hold
/// bazaar items on two checks 30 s apart (so freshly claimed items get the
/// normal sell offer first), instasell them with "Sell Inventory Now".
/// Waits while the bot is busy, during the login cleanup and before the bot
/// is in game. The product list is refreshed hourly; prices only when selling.
pub async fn inventory_watch(
    queue: CommandQueue,
    inventory: impl Fn() -> Option<String>,
    idle: impl Fn() -> bool,
) {
    let Some(client) = http() else { return };
    let mut products: std::collections::HashSet<String> = Default::default();
    let mut products_at: Option<Instant> = None;
    let mut over_since: Option<Instant> = None;
    let mut cooldown_until = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        if !IN_GAME.load(Ordering::Relaxed) || is_active() || Instant::now() < cooldown_until {
            over_since = None;
            continue;
        }
        if products_at.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
            if let Some(q) = fetch_quotes(&client).await {
                products = q.into_keys().collect();
                products_at = Some(Instant::now());
            }
        }
        if products.is_empty() {
            continue;
        }
        let Some(inv) = inventory() else { continue };
        let stacks = bazaar_stack_count(&inv, |t| products.contains(t));
        if stacks <= MAX_INVENTORY_STACKS.load(Ordering::Relaxed).max(1) {
            over_since = None;
            continue;
        }
        let first = *over_since.get_or_insert_with(Instant::now);
        if first.elapsed() < Duration::from_secs(25) || !idle() || !queue.is_empty() {
            continue;
        }
        // Fresh prices for the guard against thin books.
        let Some(quotes) = fetch_quotes(&client).await else {
            continue;
        };
        let items = bazaar_items_in_inventory(&inv, &quotes);
        if let Err(why) = instasell_ok(&items, &quotes) {
            warn!(
                "[BzInventory] {} bazaar stacks, but not instaselling: {}",
                stacks, why
            );
            cooldown_until = Instant::now() + Duration::from_secs(600);
            over_since = None;
            continue;
        }
        let worth: f64 = items
            .iter()
            .map(|i| quotes[&i.tag].best_bid * i.count as f64)
            .sum();
        info!(
            "[BzInventory] {} bazaar stacks in the inventory (max {}) — instaselling for about {:.2}M: {}",
            stacks,
            MAX_INVENTORY_STACKS.load(Ordering::Relaxed),
            worth / 1e6,
            items
                .iter()
                .map(|i| format!("{} x{}", i.name, i.count))
                .collect::<Vec<_>>()
                .join(", ")
        );
        run_cmd(
            &queue,
            CommandType::SellInventoryBz,
            Duration::from_secs(45),
        )
        .await;
        cooldown_until = Instant::now() + Duration::from_secs(90);
        over_since = None;
    }
}

/// How long a bazaar stack may sit in the inventory without a sell offer
/// before the bot lists it itself.
const LIST_AFTER: Duration = Duration::from_secs(600);
/// The same at the stack cap ([`MAX_INVENTORY_STACKS`]): Coflnet normally
/// recommends the sell within a minute, so 2 minutes still leaves it first go.
const LIST_AFTER_AT_CAP: Duration = Duration::from_secs(120);

/// Keep bazaar leftovers out of the inventory without instaselling: a bazaar
/// stack that has sat in the inventory for 10 minutes (2 at the stack cap)
/// gets a sell offer at the lowest offer −0.1, never below `sell_floor` (the
/// offer then waits above the market instead of in the inventory). One item
/// per minute, every 20 s at the cap, while the bot is idle and outside the
/// AH flip window. An item that waited the full 10 minutes had no exit
/// through Coflnet, so its BUYs are blocked for 24 h
/// (`bazaar_gates::block_no_exit`). Lots `bazaar_sell_hold` keeps back are its
/// business; their clock here starts once it lets go of them.
///
/// Only items the bot bought are listed ([`lister_may_list`]): the ledger
/// must hold the item, and hold at least as many units as the inventory has
/// (a sell offer takes every unit of the item in the inventory, so the
/// user's own units of the same product would go too).
pub async fn inventory_lister(
    queue: CommandQueue,
    inventory: impl Fn() -> Option<String>,
    idle: impl Fn() -> bool,
    in_ah_window: impl Fn() -> bool,
    free_order_slots: impl Fn() -> usize,
) {
    let mut first_seen: HashMap<String, Instant> = HashMap::new();
    let mut mixed_logged: std::collections::HashSet<String> = Default::default();
    let mut last_listed = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(20)).await;
        if !IN_GAME.load(Ordering::Relaxed)
            || !BAZAAR_FLIPS_ON.load(Ordering::Relaxed)
            || is_active()
        {
            continue;
        }
        let Some(inv) = inventory() else { continue };
        let quotes: HashMap<String, Quote> = {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&inv) else {
                continue;
            };
            let tags: Vec<String> = v
                .get("slots")
                .and_then(|s| s.as_array())
                .map(|a| {
                    a.iter()
                        .enumerate()
                        .filter(|(i, _)| (9..=44).contains(i))
                        .filter_map(|(_, x)| {
                            x.get("tag").and_then(|t| t.as_str()).map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            tags.into_iter()
                .filter_map(|t| {
                    crate::bazaar_market::quote_by_tag(&t).map(|q| {
                        (
                            t,
                            Quote {
                                best_bid: q.best_bid,
                                best_ask: q.best_ask,
                            },
                        )
                    })
                })
                .collect()
        };
        let items: Vec<InvItem> = bazaar_items_in_inventory(&inv, &quotes)
            .into_iter()
            .filter(|i| {
                let held = crate::bazaar_ledger::held_units(&i.name);
                let ok = lister_may_list(i.count, held);
                if !ok && held > 0 && !mixed_logged.contains(&i.tag) {
                    info!(
                        "[BzInventory] Not listing {}: {} in the inventory but the bot bought only {} (a sell offer would take the rest too)",
                        i.name.trim(),
                        i.count,
                        held
                    );
                    mixed_logged.insert(i.tag.clone());
                }
                ok
            })
            .collect();
        first_seen.retain(|tag, _| items.iter().any(|i| &i.tag == tag));
        let now = Instant::now();
        for it in &items {
            if crate::bazaar_sell_hold::holds(&it.name) {
                first_seen.insert(it.tag.clone(), now);
            } else {
                first_seen.entry(it.tag.clone()).or_insert(now);
            }
        }
        let at_cap = at_stack_cap(Some(&inv)).is_some();
        if !at_cap && last_listed.elapsed() < Duration::from_secs(60) {
            continue;
        }
        if in_ah_window() || !idle() || !queue.is_empty() || free_order_slots() == 0 {
            continue;
        }
        let wait = if at_cap {
            LIST_AFTER_AT_CAP
        } else {
            LIST_AFTER
        };
        let due = items
            .iter()
            .filter(|i| first_seen.get(&i.tag).is_some_and(|t| t.elapsed() >= wait))
            .max_by(|a, b| {
                let va = quotes[&a.tag].best_ask * a.count as f64;
                let vb = quotes[&b.tag].best_ask * b.count as f64;
                va.partial_cmp(&vb).unwrap_or(std::cmp::Ordering::Equal)
            });
        let Some(it) = due else { continue };
        let Some(mut price) = sell_offer_price(&quotes[&it.tag], false) else {
            continue;
        };
        let mut note = String::new();
        if let Some(floor) = sell_floor(&it.name) {
            if price < floor {
                note = format!(" (its floor; the lowest offer is {:.1})", price + 0.1);
                price = floor;
            }
        }
        let no_exit = first_seen
            .get(&it.tag)
            .is_some_and(|t| t.elapsed() >= LIST_AFTER);
        info!(
            "[BzInventory] {} x{} sat in the inventory for {} min without a sell offer{} — offering at {:.1}{}{}",
            it.name.trim(),
            it.count,
            first_seen.get(&it.tag).map(|t| t.elapsed().as_secs() / 60).unwrap_or(0),
            if at_cap { " (bazaar stack cap reached)" } else { "" },
            price,
            note,
            if no_exit { " (BUYs of it blocked 24 h)" } else { "" }
        );
        if no_exit {
            crate::bazaar_gates::block_no_exit(&it.name);
        }
        run_cmd(
            &queue,
            CommandType::BazaarSellOrder {
                item_name: it.name.clone(),
                item_tag: Some(it.tag.clone()),
                amount: it.count,
                price_per_unit: price,
            },
            Duration::from_secs(45),
        )
        .await;
        first_seen.remove(&it.tag);
        last_listed = Instant::now();
    }
}

/// Whether the leftover lister may put an inventory item up: the ledger
/// holds it (the bot bought it), and holds at least the units in the
/// inventory (`held` counts units on offer too, so it is an upper bound).
pub fn lister_may_list(inventory_units: u64, held: u64) -> bool {
    held > 0 && inventory_units <= held
}

// ── The run ─────────────────────────────────────────────────────────────────

/// Enqueue a command and wait until the queue has finished it. Interruptible:
/// a huge AH flip (Critical) takes over at once; the step it cut short is
/// then simply not done (an unsold stack ends up in the instasell).
async fn run_cmd(queue: &CommandQueue, cmd: CommandType, timeout: Duration) -> bool {
    let id = queue.enqueue(cmd, CommandPriority::High, true);
    let deadline = Instant::now() + timeout;
    while queue.contains_command_id(&id) {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    true
}

/// Cancel one order and wait for it. True only when Hypixel confirmed a cancel
/// in chat meanwhile: the command also "finishes" when it was dropped, cut
/// short by a buy, or when the click was ignored.
async fn cancel_order(
    queue: &CommandQueue,
    item_name: &str,
    is_buy: bool,
    price: f64,
    timeout: Duration,
) -> bool {
    let before = CANCELS_CONFIRMED.load(Ordering::SeqCst);
    run_cmd(
        queue,
        CommandType::ManageOrders {
            cancel_open: true,
            target_item: Some(BazaarOrderTarget {
                item_name: item_name.to_string(),
                is_buy,
                price_per_unit: Some(price),
            }),
        },
        timeout,
    )
    .await;
    CANCELS_CONFIRMED.load(Ordering::SeqCst) != before
}

/// Open the orders window (collect-only pass) and wait for its snapshot.
async fn visit_orders(
    queue: &CommandQueue,
    timeout: Duration,
) -> Option<(Vec<IngameOrder>, usize)> {
    let before = snapshot().0;
    run_cmd(
        queue,
        CommandType::ManageOrders {
            cancel_open: false,
            target_item: None,
        },
        timeout,
    )
    .await;
    let (seq, orders, claimable) = snapshot();
    (seq != before).then_some((orders, claimable))
}

/// The whole cleanup. `inventory` returns the cached inventory JSON, `say`
/// prints a line to the console / web panel chat.
pub async fn run(
    queue: CommandQueue,
    tracker: std::sync::Arc<BazaarOrderTracker>,
    inventory: impl Fn() -> Option<String>,
    say: impl Fn(String),
) {
    let started = Instant::now();
    info!("[BzCleanup] Login bazaar cleanup started — AH flips wait unless huge");
    say("§f[§4BAF§f]: §e[Bazaar] Login cleanup: collecting, re-pricing, selling...".into());
    let result = run_inner(&queue, &tracker, &inventory, &say).await;
    end();
    match result {
        Ok(summary) => {
            info!(
                "[BzCleanup] Done in {}s — {}",
                started.elapsed().as_secs(),
                summary
            );
            say(format!(
                "§f[§4BAF§f]: §a[Bazaar] Login cleanup done — {}",
                summary
            ));
        }
        Err(e) => {
            warn!(
                "[BzCleanup] Stopped after {}s: {} — AH flips resume",
                started.elapsed().as_secs(),
                e
            );
            say(format!(
                "§f[§4BAF§f]: §c[Bazaar] Login cleanup stopped: {}",
                e
            ));
        }
    }
}

async fn run_inner(
    queue: &CommandQueue,
    tracker: &BazaarOrderTracker,
    inventory: &impl Fn() -> Option<String>,
    say: &impl Fn(String),
) -> Result<String, String> {
    let client = http().ok_or("no HTTP client")?;
    // Prices and names load while the orders are being collected.
    let quotes_task = {
        let c = client.clone();
        tokio::spawn(async move { fetch_quotes(&c).await })
    };
    let names_task = {
        let c = client.clone();
        tokio::spawn(async move { fetch_bazaar_names(&c).await })
    };

    // 1. Collect filled orders. Each pass claims one; stop once nothing is
    //    claimable or two passes in a row change nothing (e.g. buy orders
    //    that need inventory space we do not have).
    let mut orders = Vec::new();
    let mut last_claimable = usize::MAX;
    let mut stuck = 0;
    for _ in 0..25 {
        if !is_active() {
            return Err("time limit reached while collecting".into());
        }
        let Some((o, claimable)) = visit_orders(queue, Duration::from_secs(45)).await else {
            stuck += 1;
            if stuck >= 2 {
                break;
            }
            continue;
        };
        orders = o;
        if claimable == 0 {
            break;
        }
        if claimable >= last_claimable {
            stuck += 1;
            if stuck >= 2 {
                break;
            }
        } else {
            stuck = 0;
        }
        last_claimable = claimable;
    }
    if orders.is_empty() {
        // Nothing open, or the window could not be read: use the latest read.
        orders = snapshot().1;
    }

    // 2. Prices, and IDs for the open orders.
    let quotes = quotes_task
        .await
        .ok()
        .flatten()
        .ok_or("Hypixel bazaar prices unavailable")?;
    let names = names_task.await.unwrap_or_default();
    let mut tag_of: HashMap<String, Option<String>> = HashMap::new();
    for (name, ..) in &orders {
        let key = norm(name);
        if tag_of.contains_key(&key) {
            continue;
        }
        let known = crate::bazaar_market::resolve_tag(&key, &names, |t| quotes.contains_key(t))
            .filter(|t| quotes.contains_key(t));
        let tag = match known {
            Some(t) => Some(t),
            None => search_tag(&client, name, &quotes).await,
        };
        if tag.is_none() {
            warn!(
                "[BzCleanup] No bazaar ID for order item \"{}\" — leaving it",
                name
            );
        }
        tag_of.insert(key, tag);
    }

    // 3. Cancel orders that lost the top spot.
    let mut cancelled = 0;
    let mut own_top_sell_tags = Vec::new();
    for (name, is_buy, amount, price) in &orders {
        if !is_active() {
            return Err("time limit reached while cancelling".into());
        }
        let Some(tag) = tag_of.get(&norm(name)).cloned().flatten() else {
            continue;
        };
        let q = quotes[&tag];
        if !is_undercut(*is_buy, *price, &q) {
            if !is_buy {
                own_top_sell_tags.push(tag);
            }
            continue;
        }
        // An undercut sell offer already at its floor would only be relisted
        // at the same price, losing its place in the queue.
        if !is_buy && sell_floor(name).is_some_and(|f| f >= *price - EPS) {
            debug!(
                "[BzCleanup] {} is undercut but already at its floor — keeping it",
                name
            );
            continue;
        }
        let best = if *is_buy { q.best_bid } else { q.best_ask };
        info!(
            "[BzCleanup] Cancelling {} {} x{} @ {:.1} — best is now {:.1}",
            if *is_buy { "BUY" } else { "SELL" },
            name,
            amount,
            price,
            best
        );
        // Twice at most: the first try can be cut short by an AH buy, or only
        // claim what a partly filled order had waiting.
        let mut ok = false;
        for _ in 0..2 {
            if ok || !is_active() {
                break;
            }
            tracker.mark_cancelling(name, *is_buy);
            ok = cancel_order(queue, name, *is_buy, *price, Duration::from_secs(45)).await;
        }
        if ok {
            cancelled += 1;
        } else {
            warn!(
                "[BzCleanup] {} was not cancelled (no confirmation from Hypixel)",
                name
            );
        }
    }

    // 4. Sell what is in the inventory now: offers first, the rest instantly.
    tokio::time::sleep(Duration::from_secs(2)).await; // let cancelled items arrive
    let inv = inventory().ok_or("inventory not available")?;
    let items = bazaar_items_in_inventory(&inv, &quotes);
    let limit = crate::bazaar_tracker::BAZAAR_ORDER_LIMIT.load(Ordering::Relaxed);
    let open_now = orders.len().saturating_sub(cancelled);
    let free_slots = limit.saturating_sub(open_now);
    let (planned, insta) = plan_sells(items, &quotes, free_slots, &own_top_sell_tags);
    // Never re-offer under the item's floor (cost after tax; 5% under after
    // 2 h). Those stay in
    // the inventory with the leftovers.
    let mut offers = Vec::new();
    for (it, price) in planned {
        match sell_floor(&it.name) {
            Some(floor) if price < floor => {
                info!(
                    "[BzCleanup] Not re-offering {} x{} at {:.1}: under its floor {:.1}",
                    it.name.trim(),
                    it.count,
                    price,
                    floor
                );
            }
            _ => offers.push((it, price)),
        }
    }
    let mut placed = 0;
    for (it, price) in &offers {
        if !is_active() {
            return Err("time limit reached while placing sell offers".into());
        }
        info!(
            "[BzCleanup] Sell offer {} x{} @ {:.1}",
            it.name, it.count, price
        );
        if run_cmd(
            queue,
            CommandType::BazaarSellOrder {
                item_name: it.name.clone(),
                item_tag: Some(it.tag.clone()),
                amount: it.count,
                price_per_unit: *price,
            },
            Duration::from_secs(45),
        )
        .await
        {
            placed += 1;
        }
    }
    let mut instasold = 0;
    if !insta.is_empty() && !INSTASELL_LEFTOVERS.load(Ordering::Relaxed) {
        info!(
            "[BzCleanup] Keeping {} leftover stack(s) for later sell offers (bazaar_instasell_leftovers is off): {}",
            insta.len(),
            insta
                .iter()
                .map(|i| format!("{} x{}", i.name, i.count))
                .collect::<Vec<_>>()
                .join(", ")
        );
    } else if !insta.is_empty() {
        match instasell_ok(&insta, &quotes) {
            Ok(()) => {
                let worth: f64 = insta
                    .iter()
                    .map(|i| quotes[&i.tag].best_bid * i.count as f64)
                    .sum();
                info!(
                    "[BzCleanup] Instaselling {} stack(s) for about {:.1}M: {}",
                    insta.len(),
                    worth / 1e6,
                    insta
                        .iter()
                        .map(|i| format!("{} x{}", i.name, i.count))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                if run_cmd(queue, CommandType::SellInventoryBz, Duration::from_secs(45)).await {
                    instasold = insta.len();
                }
            }
            Err(why) => {
                warn!("[BzCleanup] Not instaselling: {}", why);
                say(format!("§f[§4BAF§f]: §e[Bazaar] Kept leftovers: {}", why));
            }
        }
    }
    Ok(format!(
        "{} order(s) seen, {} cancelled (undercut/outbid), {} sell offer(s) placed, {} stack(s) instasold",
        orders.len(),
        cancelled,
        placed,
        instasold
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_hits_must_name_the_same_book() {
        assert!(is_search_hit_for("Legion I", "legion 1 enchant - bazaar"));
        assert!(!is_search_hit_for("Legion I", "legion 2 enchant - bazaar"));
        // Coflnet's only hits for "Ferocious Vitality V".
        assert!(!is_search_hit_for(
            "Ferocious Vitality V",
            "vivacious vitality 8 enchant - bazaar"
        ));
        assert!(is_search_hit_for(
            "§aEnchanted Titanium",
            "Enchanted Titanium"
        ));
        assert!(!is_search_hit_for("Enchanted Titanium", "Titanium"));
    }

    #[test]
    fn open_buys_are_the_buy_orders_of_a_read() {
        let read = Some((
            vec![
                ("Kismet Feather".to_string(), true, 10, 1.0),
                ("Fine Jasper Gemstone".to_string(), false, 2, 3.0),
            ],
            0,
        ));
        let buys = open_buys(&read);
        assert_eq!(buys.len(), 1);
        assert_eq!(buys[0].0, "Kismet Feather");
        assert!(open_buys(&None).is_empty());
    }

    #[test]
    fn stack_cap_counts_only_bot_bought_units() {
        let inv = |slots: Vec<(usize, &str, &str, u64)>| {
            let mut v = vec![serde_json::Value::Null; 45];
            for (i, tag, name, count) in slots {
                v[i] = serde_json::json!({"tag": tag, "displayName": name, "count": count});
            }
            serde_json::json!({ "slots": v }).to_string()
        };
        let product = |t: &str| t != "HYPERION" && t != "SKYBLOCK_MENU";
        // The ledger: 128 Enchanted Gold and 1 Glacite Jewel bought by the bot.
        let held = |n: &str| match crate::bazaar_ledger::item_key(n).as_str() {
            "enchanted gold" => 128,
            "glacite jewel" => 1,
            _ => 0,
        };
        let i = inv(vec![
            (9, "ENCHANTED_GOLD", "§aEnchanted Gold", 64),
            (10, "ENCHANTED_GOLD", "§aEnchanted Gold", 64),
            // The user's own third stack: past the 128 the ledger holds.
            (11, "ENCHANTED_GOLD", "§aEnchanted Gold", 64),
            (12, "GLACITE_JEWEL", "§9Glacite Jewel", 1),
            // A bazaar product the bot never bought (user's item / AH flip).
            (13, "ENCHANTED_DIAMOND", "§aEnchanted Diamond", 64),
            (14, "ENCHANTED_DIAMOND", "§aEnchanted Diamond", 64),
            // Not bazaar products.
            (30, "HYPERION", "§6Hyperion", 1),
            (44, "SKYBLOCK_MENU", "§aSkyBlock Menu", 1),
            // Armor slot: never counted.
            (5, "ENCHANTED_GOLD", "§aEnchanted Gold", 1),
        ]);
        assert_eq!(bot_stack_count(&i, product, held), 3);
        // Nothing bought: nothing counts, however many products are there.
        assert_eq!(bot_stack_count(&i, product, |_| 0), 0);
        // A partly sold lot: 10 units left still occupy one slot.
        assert_eq!(
            bot_stack_count(&i, product, |n| if n.contains("Gold") { 10 } else { 0 }),
            1
        );
        // Six bot stacks reach the user's cap of 6.
        let six = inv((9..15)
            .map(|s| (s, "ENCHANTED_GOLD", "Enchanted Gold", 64))
            .collect());
        assert_eq!(bot_stack_count(&six, product, |_| 6 * 64), 6);
        assert_eq!(bot_stack_count(&six, product, |_| 5 * 64), 5);
        assert_eq!(MAX_INVENTORY_STACKS.load(Ordering::Relaxed), 6);
        assert_eq!(at_stack_cap(None), None, "no inventory yet");
    }

    #[test]
    fn lister_lists_only_what_the_bot_bought() {
        assert!(lister_may_list(64, 64));
        assert!(lister_may_list(10, 64), "rest of the lot is on offer");
        assert!(
            !lister_may_list(64, 0),
            "never bought: the user's item or an AH flip"
        );
        assert!(
            !lister_may_list(128, 64),
            "the user's own units would be sold too"
        );
    }

    fn q(bid: f64, ask: f64) -> Quote {
        Quote {
            best_bid: bid,
            best_ask: ask,
        }
    }

    #[test]
    fn undercut_and_outbid_are_detected() {
        let book = q(100.0, 120.0);
        assert!(is_undercut(false, 125.0, &book), "sell above best offer");
        assert!(!is_undercut(false, 120.0, &book), "we are the best offer");
        assert!(is_undercut(true, 90.0, &book), "buy below best bid");
        assert!(!is_undercut(true, 100.0, &book), "we are the best bid");
        assert!(
            !is_undercut(false, 125.0, &q(100.0, 0.0)),
            "no offers at all"
        );
    }

    #[test]
    fn sell_price_is_one_tick_under_or_level_with_own_top() {
        assert_eq!(sell_offer_price(&q(100.0, 120.0), false), Some(119.9));
        assert_eq!(sell_offer_price(&q(100.0, 120.0), true), Some(120.0));
        assert_eq!(
            sell_offer_price(&q(100.0, 100.1), false),
            None,
            "no gap left"
        );
        assert_eq!(sell_offer_price(&q(100.0, 0.0), false), None);
    }

    #[test]
    fn widest_spread_gets_the_offer_slot() {
        let quotes: HashMap<String, Quote> = [
            ("A".to_string(), q(90.0, 100.0)),    // loss 10 x 64 = 640
            ("B".to_string(), q(1000.0, 2000.0)), // loss 1000 x 1
        ]
        .into_iter()
        .collect();
        let items = vec![
            InvItem {
                tag: "A".into(),
                name: "A".into(),
                count: 64,
            },
            InvItem {
                tag: "B".into(),
                name: "B".into(),
                count: 1,
            },
        ];
        let (offers, insta) = plan_sells(items, &quotes, 1, &[]);
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].0.tag, "B");
        assert_eq!(insta[0].tag, "A");
    }

    #[test]
    fn instasell_guard_blocks_only_big_thin_books() {
        let quotes: HashMap<String, Quote> = [
            ("THIN".to_string(), q(1_000_000.0, 5_000_000.0)),
            ("OK".to_string(), q(90.0, 100.0)),
        ]
        .into_iter()
        .collect();
        let thin = InvItem {
            tag: "THIN".into(),
            name: "Thin".into(),
            count: 1,
        };
        let ok = InvItem {
            tag: "OK".into(),
            name: "Ok".into(),
            count: 64,
        };
        assert!(instasell_ok(std::slice::from_ref(&ok), &quotes).is_ok());
        assert!(instasell_ok(&[ok, thin], &quotes).is_err());
    }

    #[test]
    fn inventory_stacks_merge_per_tag_and_skip_non_bazaar() {
        let quotes: HashMap<String, Quote> = [("TREASURITE".to_string(), q(1.0, 2.0))]
            .into_iter()
            .collect();
        let mut slots = vec![serde_json::Value::Null; 45];
        slots[10] = serde_json::json!({"tag":"TREASURITE","count":64,"displayName":"§aTreasurite"});
        slots[11] = serde_json::json!({"tag":"TREASURITE","count":10,"displayName":"§aTreasurite"});
        slots[12] = serde_json::json!({"tag":"HYPERION","count":1,"displayName":"Hyperion"});
        slots[5] = serde_json::json!({"tag":"TREASURITE","count":5}); // armor slot, ignored
        let inv = serde_json::json!({ "slots": slots }).to_string();
        let items = bazaar_items_in_inventory(&inv, &quotes);
        assert_eq!(
            items,
            vec![InvItem {
                tag: "TREASURITE".into(),
                name: "Treasurite".into(),
                count: 74
            }]
        );
    }

    #[test]
    fn stack_count_counts_bazaar_slots_only() {
        let mut slots = vec![serde_json::Value::Null; 45];
        slots[9] = serde_json::json!({"tag":"TREASURITE","count":64});
        slots[10] = serde_json::json!({"tag":"TREASURITE","count":64});
        slots[20] = serde_json::json!({"tag":"HYPERION","count":1});
        slots[44] = serde_json::json!({"tag":"RUSTY_COIN","count":3});
        slots[2] = serde_json::json!({"tag":"RUSTY_COIN","count":3}); // armor/crafting, ignored
        let inv = serde_json::json!({ "slots": slots }).to_string();
        assert_eq!(bazaar_stack_count(&inv, |t| t != "HYPERION"), 3);
    }

    #[test]
    fn huge_flips_pass_while_active() {
        begin();
        assert!(!allows_ah_flip(30_000_000, 25_000_000, 30_000_000));
        assert!(allows_ah_flip(1_000_000_000, 800_000_000, 30_000_000));
        end();
        assert!(allows_ah_flip(30_000_000, 25_000_000, 30_000_000));
    }
}

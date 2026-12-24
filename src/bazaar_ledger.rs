//! Bazaar cost basis and realised profit, from Hypixel's own chat lines.
//!
//! The bot's older profit numbers came from the order tracker (prices of the
//! orders the bot *thought* it claimed) and Coflnet's per-item totals, and were
//! wrong in both directions. The
//! claim lines are exact, so this ledger is built from them only:
//!
//! - `[Bazaar] Claimed 4x Refined Tungsten worth 12,005,314 coins bought for
//!   3,001,328 each!` pushes a lot of 4 at 12,005,314 / 4 into a per-item FIFO.
//! - `[Bazaar] Claimed 10,782,154 coins from selling 4x Refined Tungsten at
//!   2,726,208 each!` (sell offer) and `[Bazaar] Sold 15x Packmaster Shard for
//!   34,500,207 coins!` (instasell) consume the oldest lots; the coins are
//!   already after tax, so realised = coins − FIFO cost.
//!
//! Items are keyed by [`item_key`], which drops colour codes and the gem icons
//! (`\u{e003}` …) so `"4x \u{e003} Flawless Sapphire Gemstone"` and the order
//! window's `"Flawless Sapphire Gemstone"` are the same item.
//!
//! The lots persist in `bazaar_ledger.json` next to the executable (loaded
//! once, written on every change). Lots older than [`MAX_LOT_AGE_SECS`] are
//! dropped: anything held that long left the inventory some other way.
//! Instabuys (`[Bazaar] Bought …`) are not recorded: the only one the bot makes
//! is the Booster Cookie it eats.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

/// File name of the persisted lots, next to the executable.
const LEDGER_FILE: &str = "bazaar_ledger.json";
/// Lots older than this are dropped (14 days).
pub const MAX_LOT_AGE_SECS: u64 = 14 * 24 * 3600;
/// How long a sell-offer claim waits for its "order collected" report to pick
/// it up. The chat line arrives ~0.2 s before the bot's collect event.
const RECENT_SALE_TTL: Duration = Duration::from_secs(30);
/// Most sell claims kept waiting for a report.
const RECENT_SALE_CAP: usize = 64;

// ── Item keys ───────────────────────────────────────────────────────────────

/// Normalised item name: ASCII letters and digits, lowercased, every other run
/// of characters (spaces, `'`, gem icons, colour codes) collapsed to one space,
/// trimmed. `"§a\u{e003} Flawless Sapphire Gemstone"` → `"flawless sapphire
/// gemstone"`, `"Blast o' Lantern"` → `"blast o lantern"`.
pub fn item_key(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars();
    let mut gap = false;
    while let Some(c) = chars.next() {
        if c == '§' {
            chars.next();
            gap = true;
        } else if c.is_ascii_alphanumeric() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c.to_ascii_lowercase());
        } else {
            gap = true;
        }
    }
    out
}

/// Item name as shown to people: colour codes and leading icons removed.
fn display_name(raw: &str) -> String {
    let no_colour = crate::utils::remove_minecraft_colors(raw);
    no_colour
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .trim()
        .to_string()
}

// ── Chat lines ──────────────────────────────────────────────────────────────

/// A bazaar chat line the ledger cares about.
#[derive(Debug, Clone, PartialEq)]
pub enum BazaarChatLine {
    /// Claimed buy-order fill: `count` units costing `total` coins.
    BuyClaim {
        item: String,
        count: u64,
        total: f64,
        price_each: f64,
    },
    /// Claimed sell-offer fill: `coins` received after tax.
    SellClaim {
        item: String,
        count: u64,
        coins: f64,
        price_each: f64,
    },
    /// Instasell ("Sell Instantly" / "Sell Inventory Now"): `coins` after tax.
    Instasell {
        item: String,
        count: u64,
        coins: f64,
    },
}

static BUY_CLAIM_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^\[Bazaar\] Claimed ([\d,]+)x (.+?) worth ([\d,.]+) coins bought for ([\d,.]+) each!",
    )
    .unwrap()
});
static SELL_CLAIM_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^\[Bazaar\] Claimed ([\d,.]+) coins from selling ([\d,]+)x (.+?) at ([\d,.]+) each!",
    )
    .unwrap()
});
static INSTASELL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^\[Bazaar\] Sold ([\d,]+)x (.+?) for ([\d,.]+) coins!").unwrap());

fn parse_count(s: &str) -> Option<u64> {
    s.replace(',', "").parse().ok()
}

fn parse_coins(s: &str) -> Option<f64> {
    s.replace(',', "")
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

/// Parse a colour-stripped Hypixel chat line. Only lines that start with
/// `[Bazaar]` match, so a player typing the same text is ignored.
pub fn parse_chat_line(clean: &str) -> Option<BazaarChatLine> {
    let line = clean.trim();
    if !line.starts_with("[Bazaar] ") {
        return None;
    }
    if let Some(c) = BUY_CLAIM_RE.captures(line) {
        let count = parse_count(&c[1]).filter(|n| *n > 0)?;
        let price_each = parse_coins(&c[4])?;
        let total = parse_coins(&c[3]).unwrap_or(price_each * count as f64);
        return Some(BazaarChatLine::BuyClaim {
            item: display_name(&c[2]),
            count,
            total,
            price_each,
        });
    }
    if let Some(c) = SELL_CLAIM_RE.captures(line) {
        return Some(BazaarChatLine::SellClaim {
            coins: parse_coins(&c[1])?,
            count: parse_count(&c[2]).filter(|n| *n > 0)?,
            item: display_name(&c[3]),
            price_each: parse_coins(&c[4])?,
        });
    }
    if let Some(c) = INSTASELL_RE.captures(line) {
        return Some(BazaarChatLine::Instasell {
            count: parse_count(&c[1]).filter(|n| *n > 0)?,
            item: display_name(&c[2]),
            coins: parse_coins(&c[3])?,
        });
    }
    None
}

// ── The FIFO book ───────────────────────────────────────────────────────────

/// Units bought together at one price.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Lot {
    pub count: u64,
    pub price_each: f64,
    pub bought_unix: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ItemBook {
    /// Display name of the last claim, for people reading the file.
    name: String,
    /// Oldest first.
    lots: VecDeque<Lot>,
}

/// Per-item FIFO lots. Pure data: the module-level functions wrap one shared
/// instance with locking and persistence.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    items: HashMap<String, ItemBook>,
}

/// What a sale did to the book.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SaleOutcome {
    /// FIFO cost of the units that had one.
    pub cost: f64,
    /// Units of the sale that were found in the book.
    pub units_with_cost: u64,
    /// coins − cost, or None when part of the sale had no known cost.
    pub profit: Option<f64>,
}

impl Ledger {
    /// Add a lot.
    pub fn buy(&mut self, item_name: &str, count: u64, price_each: f64, now: u64) {
        let key = item_key(item_name);
        if key.is_empty() || count == 0 || !price_each.is_finite() || price_each < 0.0 {
            return;
        }
        let book = self.items.entry(key).or_default();
        book.name = display_name(item_name);
        book.lots.push_back(Lot {
            count,
            price_each,
            bought_unix: now,
        });
    }

    /// Consume `count` units, oldest lots first, for a sale that paid `coins`.
    /// When the book holds fewer units, what it holds is still consumed and the
    /// profit is None.
    pub fn sell(&mut self, item_name: &str, count: u64, coins: f64) -> SaleOutcome {
        let key = item_key(item_name);
        let mut remaining = count;
        let mut cost = 0.0;
        if let Some(book) = self.items.get_mut(&key) {
            while remaining > 0 {
                let Some(front) = book.lots.front_mut() else {
                    break;
                };
                let take = remaining.min(front.count);
                cost += take as f64 * front.price_each;
                front.count -= take;
                remaining -= take;
                if front.count == 0 {
                    book.lots.pop_front();
                }
            }
            if book.lots.is_empty() {
                self.items.remove(&key);
            }
        }
        SaleOutcome {
            cost,
            units_with_cost: count - remaining,
            profit: (count > 0 && remaining == 0).then_some(coins - cost),
        }
    }

    /// Drop lots bought more than [`MAX_LOT_AGE_SECS`] before `now`. Returns
    /// whether anything was dropped.
    pub fn prune(&mut self, now: u64) -> bool {
        let mut changed = false;
        self.items.retain(|_, book| {
            let before = book.lots.len();
            book.lots
                .retain(|lot| now.saturating_sub(lot.bought_unix) <= MAX_LOT_AGE_SECS);
            changed |= book.lots.len() != before;
            !book.lots.is_empty()
        });
        changed
    }

    fn book(&self, item_name: &str) -> Option<&ItemBook> {
        self.items.get(&item_key(item_name))
    }

    pub fn held_units(&self, item_name: &str) -> u64 {
        self.book(item_name)
            .map(|b| b.lots.iter().map(|l| l.count).sum())
            .unwrap_or(0)
    }

    pub fn avg_cost(&self, item_name: &str) -> Option<f64> {
        let book = self.book(item_name)?;
        let units: u64 = book.lots.iter().map(|l| l.count).sum();
        if units == 0 {
            return None;
        }
        let cost: f64 = book
            .lots
            .iter()
            .map(|l| l.count as f64 * l.price_each)
            .sum();
        Some(cost / units as f64)
    }

    pub fn oldest_lot_unix(&self, item_name: &str) -> Option<u64> {
        self.book(item_name)?
            .lots
            .iter()
            .map(|l| l.bought_unix)
            .min()
    }

    /// Cost of everything held.
    pub fn held_cost(&self) -> f64 {
        self.items
            .values()
            .flat_map(|b| b.lots.iter())
            .map(|l| l.count as f64 * l.price_each)
            .sum()
    }
}

// ── Shared instance ─────────────────────────────────────────────────────────

/// Realised bazaar results since the process started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct SessionStats {
    /// Sum of realised profit over sales with a known cost.
    pub realised_profit: f64,
    /// Sales (sell-offer claims + instasells).
    pub sales: u32,
    pub instasells: u32,
    pub wins: u32,
    pub losses: u32,
    /// Sales with part of the cost unknown (bought before the ledger existed).
    pub unknown_cost_sales: u32,
    /// Coins received from all sales, after tax.
    pub proceeds: f64,
}

/// One realised sale, as reported to chat / webhook.
#[derive(Debug, Clone, PartialEq)]
pub struct SaleReport {
    pub item: String,
    pub count: u64,
    /// Coins received, after tax.
    pub coins: f64,
    /// FIFO cost of the units that had one.
    pub cost: f64,
    pub profit: Option<f64>,
}

/// What [`observe_chat_line`] recorded.
#[derive(Debug, Clone, PartialEq)]
pub enum LedgerChatEvent {
    BuyClaim {
        item: String,
        count: u64,
        price_each: f64,
    },
    SellClaim(SaleReport),
    Instasell(SaleReport),
}

static LEDGER: Lazy<Mutex<Ledger>> = Lazy::new(|| Mutex::new(load()));
static SESSION: Lazy<Mutex<SessionStats>> = Lazy::new(|| Mutex::new(SessionStats::default()));
/// Sell-offer claims not yet picked up by the "order collected" report.
static RECENT_SELL_CLAIMS: Lazy<Mutex<VecDeque<(Instant, SaleReport)>>> =
    Lazy::new(|| Mutex::new(VecDeque::new()));

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn ledger_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(std::env::current_exe().ok()?.parent()?.join(LEDGER_FILE))
}

fn load() -> Ledger {
    let Some(path) = ledger_path() else {
        return Ledger::default();
    };
    let mut ledger = match std::fs::read_to_string(&path) {
        Ok(json) => match serde_json::from_str::<Ledger>(&json) {
            Ok(l) => l,
            Err(e) => {
                warn!(
                    "[BazaarLedger] {} is unreadable ({}), starting empty",
                    path.display(),
                    e
                );
                let _ = std::fs::rename(&path, path.with_extension("json.bad"));
                Ledger::default()
            }
        },
        Err(_) => Ledger::default(),
    };
    ledger.prune(now_unix());
    info!(
        "[BazaarLedger] Loaded {} items, {:.0} coins at cost",
        ledger.items.len(),
        ledger.held_cost()
    );
    ledger
}

/// Write the book to disk (temp file + rename, so a crash never leaves half a
/// file). Called with the ledger lock held so writes can't land out of order;
/// the file is a few KB.
fn save(ledger: &Ledger) {
    let Some(path) = ledger_path() else {
        return;
    };
    let json = match serde_json::to_string(ledger) {
        Ok(j) => j,
        Err(e) => {
            warn!("[BazaarLedger] Failed to serialize: {}", e);
            return;
        }
    };
    if let Err(e) = crate::utils::write_atomic(&path, json.as_bytes(), false) {
        warn!("[BazaarLedger] Failed to write {}: {}", path.display(), e);
    }
}

/// Record a claimed buy-order fill: `count` units bought at `price_each`.
pub fn record_buy_claim(item_name: &str, count: u64, price_each: f64) {
    let now = now_unix();
    let mut ledger = LEDGER.lock();
    ledger.prune(now);
    ledger.buy(item_name, count, price_each, now);
    save(&ledger);
}

/// Record a sale (sell-offer claim or instasell) of `count` units that paid
/// `coins` after tax. Returns the realised profit against the FIFO cost of
/// those units, or None when the cost of some of them is unknown.
pub fn record_sale(item_name: &str, count: u64, coins: f64) -> Option<f64> {
    sell_and_count(item_name, count, coins).profit
}

fn sell_and_count(item_name: &str, count: u64, coins: f64) -> SaleOutcome {
    let outcome = {
        let mut ledger = LEDGER.lock();
        let pruned = ledger.prune(now_unix());
        let outcome = ledger.sell(item_name, count, coins);
        if pruned || outcome.units_with_cost > 0 {
            save(&ledger);
        }
        outcome
    };
    let mut s = SESSION.lock();
    s.sales += 1;
    s.proceeds += coins;
    match outcome.profit {
        Some(p) => {
            s.realised_profit += p;
            if p >= 0.0 {
                s.wins += 1;
            } else {
                s.losses += 1;
            }
        }
        None => s.unknown_cost_sales += 1,
    }
    outcome
}

/// Units of this item bought and not yet sold (in the inventory or on offer).
pub fn held_units(item_name: &str) -> u64 {
    let mut ledger = LEDGER.lock();
    ledger.prune(now_unix());
    ledger.held_units(item_name)
}

/// Average cost per unit of the held units (FIFO lots), None if none held or
/// unknown.
pub fn avg_cost(item_name: &str) -> Option<f64> {
    let mut ledger = LEDGER.lock();
    ledger.prune(now_unix());
    ledger.avg_cost(item_name)
}

/// Unix seconds when the oldest held lot of this item was bought.
pub fn oldest_lot_unix(item_name: &str) -> Option<u64> {
    let mut ledger = LEDGER.lock();
    ledger.prune(now_unix());
    ledger.oldest_lot_unix(item_name)
}

/// Names of the items with unsold units.
pub fn held_names() -> Vec<String> {
    let mut ledger = LEDGER.lock();
    ledger.prune(now_unix());
    ledger
        .items
        .values()
        .filter(|b| b.lots.iter().any(|l| l.count > 0))
        .map(|b| b.name.clone())
        .collect()
}

/// Cost of everything the ledger says is held.
pub fn held_cost() -> f64 {
    LEDGER.lock().held_cost()
}

/// Realised results since the process started.
pub fn session_stats() -> SessionStats {
    *SESSION.lock()
}

/// Feed one colour-stripped chat line. Records buy claims, sell claims and
/// instasells and says what it recorded; any other line returns None. Sell
/// claims are also kept for [`take_recent_sell_claim`].
pub fn observe_chat_line(clean: &str) -> Option<LedgerChatEvent> {
    match parse_chat_line(clean)? {
        BazaarChatLine::BuyClaim {
            item, count, total, ..
        } => {
            // `worth` is what was paid; per unit it can carry a fraction.
            let price_each = total / count as f64;
            record_buy_claim(&item, count, price_each);
            Some(LedgerChatEvent::BuyClaim {
                item,
                count,
                price_each,
            })
        }
        BazaarChatLine::SellClaim {
            item, count, coins, ..
        } => {
            let o = sell_and_count(&item, count, coins);
            let report = SaleReport {
                item,
                count,
                coins,
                cost: o.cost,
                profit: o.profit,
            };
            let mut recent = RECENT_SELL_CLAIMS.lock();
            recent.retain(|(at, _)| at.elapsed() < RECENT_SALE_TTL);
            if recent.len() >= RECENT_SALE_CAP {
                recent.pop_front();
            }
            recent.push_back((Instant::now(), report.clone()));
            Some(LedgerChatEvent::SellClaim(report))
        }
        BazaarChatLine::Instasell { item, count, coins } => {
            let o = sell_and_count(&item, count, coins);
            SESSION.lock().instasells += 1;
            Some(LedgerChatEvent::Instasell(SaleReport {
                item,
                count,
                coins,
                cost: o.cost,
                profit: o.profit,
            }))
        }
    }
}

/// The sell-offer claim behind an "order collected" event for this item, seen
/// in chat in the last 30 s. Prefers one of `count` units, else the oldest.
/// Each claim is handed out once.
pub fn take_recent_sell_claim(item_name: &str, count: Option<u64>) -> Option<SaleReport> {
    let key = item_key(item_name);
    let mut recent = RECENT_SELL_CLAIMS.lock();
    recent.retain(|(at, _)| at.elapsed() < RECENT_SALE_TTL);
    let same_item = |r: &SaleReport| item_key(&r.item) == key;
    let pos = count
        .and_then(|n| {
            recent
                .iter()
                .position(|(_, r)| same_item(r) && r.count == n)
        })
        .or_else(|| recent.iter().position(|(_, r)| same_item(r)))?;
    recent.remove(pos).map(|(_, r)| r)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lines as Hypixel sends them, colour-stripped.
    const BUY_TUNGSTEN: &str =
        "[Bazaar] Claimed 4x Refined Tungsten worth 12,005,314 coins bought for 3,001,328 each!";
    const SELL_TUNGSTEN: &str =
        "[Bazaar] Claimed 10,782,154 coins from selling 4x Refined Tungsten at 2,726,208 each!";
    const INSTASELL_SHARD: &str = "[Bazaar] Sold 15x Packmaster Shard for 34,500,207 coins!";
    const BUY_SAPPHIRE: &str = "[Bazaar] Claimed 4x \u{e003} Flawless Sapphire Gemstone worth 9,575,949 coins bought for 2,393,987 each!";
    const SELL_SAPPHIRE: &str = "[Bazaar] Claimed 10,138,765 coins from selling 4x \u{e003} Flawless Sapphire Gemstone at 2,563,531 each!";
    const INSTASELL_RUBY: &str =
        "[Bazaar] Sold 4x \u{e010} Flawless Ruby Gemstone for 8,252,480 coins!";
    const BUY_MUSHROOMS: &str =
        "[Bazaar] Claimed 7x Digested Mushrooms worth 1,291.5 coins bought for 184.5 each!";

    #[test]
    fn item_key_strips_icons_colours_and_punctuation() {
        assert_eq!(
            item_key("\u{e003} Flawless Sapphire Gemstone"),
            "flawless sapphire gemstone"
        );
        assert_eq!(
            item_key("§a\u{e00d}  Fine Jade Gemstone "),
            "fine jade gemstone"
        );
        assert_eq!(item_key("Blast o' Lantern"), "blast o lantern");
        assert_eq!(item_key("Recombobulator 3000"), "recombobulator 3000");
        assert_eq!(item_key("§6Wither §lCatalyst"), "wither catalyst");
    }

    #[test]
    fn parses_buy_claim() {
        assert_eq!(
            parse_chat_line(BUY_TUNGSTEN),
            Some(BazaarChatLine::BuyClaim {
                item: "Refined Tungsten".into(),
                count: 4,
                total: 12_005_314.0,
                price_each: 3_001_328.0,
            })
        );
    }

    #[test]
    fn parses_sell_claim() {
        assert_eq!(
            parse_chat_line(SELL_TUNGSTEN),
            Some(BazaarChatLine::SellClaim {
                item: "Refined Tungsten".into(),
                count: 4,
                coins: 10_782_154.0,
                price_each: 2_726_208.0,
            })
        );
    }

    #[test]
    fn parses_instasell() {
        assert_eq!(
            parse_chat_line(INSTASELL_SHARD),
            Some(BazaarChatLine::Instasell {
                item: "Packmaster Shard".into(),
                count: 15,
                coins: 34_500_207.0,
            })
        );
    }

    #[test]
    fn parses_gem_names_without_icon() {
        let Some(BazaarChatLine::BuyClaim { item, count, .. }) = parse_chat_line(BUY_SAPPHIRE)
        else {
            panic!("buy claim not parsed");
        };
        assert_eq!((item.as_str(), count), ("Flawless Sapphire Gemstone", 4));
        let Some(BazaarChatLine::SellClaim { item, coins, .. }) = parse_chat_line(SELL_SAPPHIRE)
        else {
            panic!("sell claim not parsed");
        };
        assert_eq!(item, "Flawless Sapphire Gemstone");
        assert_eq!(coins, 10_138_765.0);
        let Some(BazaarChatLine::Instasell { item, .. }) = parse_chat_line(INSTASELL_RUBY) else {
            panic!("instasell not parsed");
        };
        assert_eq!(item, "Flawless Ruby Gemstone");
    }

    #[test]
    fn parses_fractional_prices() {
        let Some(BazaarChatLine::BuyClaim {
            total, price_each, ..
        }) = parse_chat_line(BUY_MUSHROOMS)
        else {
            panic!("buy claim not parsed");
        };
        assert_eq!(total, 1_291.5);
        assert_eq!(price_each, 184.5);
    }

    #[test]
    fn ignores_other_lines_and_player_chat() {
        assert!(parse_chat_line("[Bazaar] Claiming order...").is_none());
        assert!(
            parse_chat_line("[Bazaar] Bought 1x Booster Cookie for 14,193,996 coins!").is_none()
        );
        assert!(parse_chat_line(
            "[Bazaar] Cancelled! Refunded 2x Precursor Gear from cancelling Sell Offer!"
        )
        .is_none());
        assert!(parse_chat_line(&format!("[MVP+] Someone: {}", INSTASELL_SHARD)).is_none());
        assert!(parse_chat_line("").is_none());
    }

    #[test]
    fn fifo_realises_tungsten_loss() {
        let mut l = Ledger::default();
        l.buy("Refined Tungsten", 4, 12_005_314.0 / 4.0, 100);
        let o = l.sell("Refined Tungsten", 4, 10_782_154.0);
        assert_eq!(o.units_with_cost, 4);
        assert!((o.profit.unwrap() - (10_782_154.0 - 12_005_314.0)).abs() < 1e-6);
        assert_eq!(l.held_units("Refined Tungsten"), 0);
        assert!(l.items.is_empty());
    }

    #[test]
    fn fifo_consumes_oldest_lots_across_partial_sells() {
        let mut l = Ledger::default();
        l.buy("Glacite Jewel", 30, 70_000.0, 100);
        l.buy("glacite jewel", 30, 72_000.0, 200);
        assert_eq!(l.held_units("Glacite Jewel"), 60);
        assert_eq!(l.avg_cost("Glacite Jewel"), Some(71_000.0));
        // Partial sell of 20 takes from the first lot only.
        let o = l.sell("Glacite Jewel", 20, 1_500_000.0);
        assert_eq!(o.cost, 20.0 * 70_000.0);
        assert_eq!(o.profit, Some(1_500_000.0 - 1_400_000.0));
        // The next 20 straddle both lots.
        let o = l.sell("Glacite Jewel", 20, 1_500_000.0);
        assert_eq!(o.cost, 10.0 * 70_000.0 + 10.0 * 72_000.0);
        assert_eq!(l.held_units("Glacite Jewel"), 20);
        assert_eq!(l.oldest_lot_unix("Glacite Jewel"), Some(200));
    }

    #[test]
    fn unknown_cost_consumes_what_exists_and_returns_none() {
        let mut l = Ledger::default();
        l.buy("Packmaster Shard", 5, 3_000_000.0, 100);
        let o = l.sell("Packmaster Shard", 15, 34_500_207.0);
        assert_eq!(o.profit, None);
        assert_eq!(o.units_with_cost, 5);
        assert_eq!(o.cost, 15_000_000.0);
        assert_eq!(l.held_units("Packmaster Shard"), 0);
        // Nothing at all known.
        let o = l.sell("Never Bought", 1, 10.0);
        assert_eq!((o.profit, o.units_with_cost), (None, 0));
    }

    #[test]
    fn gem_icon_and_plain_name_share_a_book() {
        let mut l = Ledger::default();
        l.buy("\u{e003} Flawless Sapphire Gemstone", 4, 2_393_987.25, 100);
        assert_eq!(l.held_units("Flawless Sapphire Gemstone"), 4);
        let o = l.sell("flawless sapphire gemstone", 4, 10_138_765.0);
        assert!(o.profit.unwrap() > 0.0);
    }

    #[test]
    fn prune_drops_lots_older_than_14_days() {
        let mut l = Ledger::default();
        l.buy("Old", 1, 10.0, 1_000);
        l.buy("New", 1, 10.0, 1_000 + MAX_LOT_AGE_SECS);
        assert!(l.prune(1_001 + MAX_LOT_AGE_SECS));
        assert_eq!(l.held_units("Old"), 0);
        assert_eq!(l.held_units("New"), 1);
        assert!(!l.prune(1_001 + MAX_LOT_AGE_SECS));
    }

    #[test]
    fn ignores_bad_buys() {
        let mut l = Ledger::default();
        l.buy("", 4, 10.0, 1);
        l.buy("Item", 0, 10.0, 1);
        l.buy("Item", 1, f64::NAN, 1);
        assert!(l.items.is_empty());
    }

    #[test]
    fn ledger_round_trips_through_json() {
        let mut l = Ledger::default();
        l.buy("Refined Tungsten", 4, 3_001_328.5, 42);
        let json = serde_json::to_string(&l).unwrap();
        let back: Ledger = serde_json::from_str(&json).unwrap();
        assert_eq!(back.held_units("Refined Tungsten"), 4);
        assert_eq!(back.avg_cost("Refined Tungsten"), Some(3_001_328.5));
        assert_eq!(back.oldest_lot_unix("Refined Tungsten"), Some(42));
        assert!(serde_json::from_str::<Ledger>("{}").is_ok());
    }

    /// The shared instance, end to end through chat lines. Uses item names no
    /// other test touches (tests share the global ledger).
    #[test]
    fn observe_chat_line_feeds_shared_ledger_and_recent_claims() {
        let buy = "[Bazaar] Claimed 4x Ledger Test Tungsten worth 12,005,314 coins bought for 3,001,328 each!";
        let sell = "[Bazaar] Claimed 10,782,154 coins from selling 4x Ledger Test Tungsten at 2,726,208 each!";
        assert!(matches!(
            observe_chat_line(buy),
            Some(LedgerChatEvent::BuyClaim { count: 4, .. })
        ));
        assert_eq!(held_units("Ledger Test Tungsten"), 4);
        assert_eq!(avg_cost("ledger test tungsten"), Some(12_005_314.0 / 4.0));
        assert!(oldest_lot_unix("Ledger Test Tungsten").is_some());
        let Some(LedgerChatEvent::SellClaim(report)) = observe_chat_line(sell) else {
            panic!("sell claim not recorded");
        };
        assert_eq!(report.profit, Some(10_782_154.0 - 12_005_314.0));
        assert_eq!(held_units("Ledger Test Tungsten"), 0);
        // The collect event picks the claim up once.
        let taken = take_recent_sell_claim("Ledger Test Tungsten", Some(4)).unwrap();
        assert_eq!(taken, report);
        assert!(take_recent_sell_claim("Ledger Test Tungsten", None).is_none());

        let insta = "[Bazaar] Sold 2x Ledger Test Shard for 100 coins!";
        record_buy_claim("Ledger Test Shard", 2, 40.0);
        let Some(LedgerChatEvent::Instasell(r)) = observe_chat_line(insta) else {
            panic!("instasell not recorded");
        };
        assert_eq!(r.profit, Some(20.0));
        assert!(take_recent_sell_claim("Ledger Test Shard", None).is_none());
        assert_eq!(record_sale("Ledger Test Nothing", 1, 5.0), None);
        assert!(session_stats().sales >= 3);
    }

    #[test]
    fn take_recent_sell_claim_prefers_matching_count() {
        let a = "[Bazaar] Claimed 100 coins from selling 3x Ledger Pick Item at 34 each!";
        let b = "[Bazaar] Claimed 200 coins from selling 6x Ledger Pick Item at 34 each!";
        observe_chat_line(a);
        observe_chat_line(b);
        assert_eq!(
            take_recent_sell_claim("Ledger Pick Item", Some(6)).map(|r| r.count),
            Some(6)
        );
        assert_eq!(
            take_recent_sell_claim("Ledger Pick Item", Some(64)).map(|r| r.count),
            Some(3)
        );
        assert!(take_recent_sell_claim("Ledger Pick Item", None).is_none());
    }
}

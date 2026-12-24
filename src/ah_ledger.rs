//! Auction house cost basis and realised profit.
//!
//! `ah_total` used to be the profit *expected* when an item was bought, never
//! corrected afterwards, and read about 43% too high. This ledger books a flip
//! when its money arrives instead:
//!
//! - `You purchased X for N coins!` opens a lot (one lot per copy of an item).
//! - Every listing, relists included, adds its listing fee to the lot.
//! - `You collected N coins from selling X to Y in an auction!` closes it:
//!   realised = coins − buy price − all its listing fees. Hypixel's figure is
//!   already after the 1% claim tax. The line is also sent when a sale made
//!   while the bot was offline is claimed at the next login.
//!
//! A sale without a known buy price is counted on its own (`unknown_cost_*`)
//! and never added to the profit.
//!
//! The lots and the session totals live in one file, `ah_ledger.json` next to
//! the executable, so a restart can't separate a booked sale from its total.
//! Callers only change memory; a background thread writes the file (temp file +
//! rename).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

/// File name of the persisted ledger, next to the executable.
const LEDGER_FILE: &str = "ah_ledger.json";
/// Lots neither bought nor listed for this long are dropped (30 days): the item
/// left some other way.
const MAX_LOT_AGE_SECS: u64 = 30 * 24 * 3600;
/// How long the name in "BIN Auction started for X!" waits for its listing
/// event, which follows in the same chat handler.
const LISTED_NAME_TTL: Duration = Duration::from_secs(10);

// ── Fees ────────────────────────────────────────────────────────────────────

/// Fee paid when a BIN goes up at `price`.
pub fn listing_fee(price: u64) -> u64 {
    if price < 10_000_000 {
        price / 100
    } else if price < 100_000_000 {
        price * 2 / 100
    } else {
        price * 25 / 1000
    }
}

/// Coins Hypixel pays out for a sale at `price`: 1% claim tax from 1M up.
pub fn after_claim_tax(price: u64) -> u64 {
    if price < 1_000_000 {
        price
    } else {
        price - price / 100
    }
}

// ── Names and chat lines ────────────────────────────────────────────────────

/// Normalised item name: ASCII letters, digits and stars (✪, ➊–➎), lowercased,
/// everything else collapsed to one space. Icons in front of a name come and go
/// between chat lines; the stars stay, because a ✪✪ and a ✪✪✪✪✪ copy of one
/// item can be held together.
pub fn item_key(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars();
    let mut gap = false;
    while let Some(c) = chars.next() {
        if c == '§' {
            chars.next();
            gap = true;
        } else if c.is_ascii_alphanumeric() || c == '✪' || ('➊'..='➎').contains(&c) {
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

#[derive(Debug, Clone, PartialEq)]
enum AhChatLine {
    /// Money for a sold auction, after the claim tax.
    Collected { item: String, coins: u64 },
    /// Our listing went up. Hypixel's own spelling of the name.
    Listed { item: String },
    /// Cancelled, or claimed back unsold: the item is in the inventory again.
    Returned { item: String },
}

/// Parse a colour-stripped chat line. All patterns are anchored at the start of
/// the line, so a player typing the same text (`[MVP+] Name: …`) is ignored.
fn parse_chat_line(clean: &str) -> Option<AhChatLine> {
    let line = clean.trim();
    if let Some(rest) = line.strip_prefix("You collected ") {
        let (coins, rest) = rest.split_once(" coins from selling ")?;
        let (item, _buyer) = rest.strip_suffix(" in an auction!")?.rsplit_once(" to ")?;
        return Some(AhChatLine::Collected {
            item: item.trim().to_string(),
            coins: coins.replace(',', "").parse().ok()?,
        });
    }
    if let Some(rest) = line.strip_prefix("BIN Auction started for ") {
        return Some(AhChatLine::Listed {
            item: rest.strip_suffix('!')?.trim().to_string(),
        });
    }
    if let Some(rest) = line.strip_prefix("You canceled your auction for ") {
        return Some(AhChatLine::Returned {
            item: rest.strip_suffix('!')?.trim().to_string(),
        });
    }
    if let Some(rest) = line.strip_prefix("You claimed ") {
        let (item, _) = rest.split_once(" back from your expired auction")?;
        return Some(AhChatLine::Returned {
            item: item.trim().to_string(),
        });
    }
    None
}

// ── The book ────────────────────────────────────────────────────────────────

/// One bought (or only listed) item that has not been sold yet.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AhLot {
    pub name: String,
    /// Buy price. None when the bot never saw the purchase.
    #[serde(default)]
    pub cost: Option<u64>,
    /// Expected price while it is not listed: Coflnet's target, after a cancel
    /// the last list price.
    #[serde(default)]
    pub target: Option<u64>,
    /// Listing fees paid so far, relists included.
    #[serde(default)]
    pub fees: u64,
    /// Price of the current listing, None while in the inventory.
    #[serde(default)]
    pub listed_price: Option<u64>,
    /// When it was bought or last listed.
    #[serde(default)]
    pub touched_unix: u64,
}

/// Realised results since the profit session started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionStats {
    /// Coins received − buy price − listing fees, over sales with a known cost.
    pub realised_profit: i64,
    /// Sales behind `realised_profit`.
    pub sales: u32,
    pub wins: u32,
    pub losses: u32,
    /// Sales whose buy price is unknown. Not part of `realised_profit`.
    pub unknown_cost_sales: u32,
    /// Coins received from those, after the claim tax and known listing fees.
    pub unknown_cost_proceeds: i64,
}

/// What the unsold lots are worth.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct HeldSummary {
    /// Unsold items with a known buy price.
    pub items: u32,
    /// Their buy cost.
    pub cost: u64,
    /// Listing fees already paid on them; booked when they sell.
    pub fees_paid: u64,
    /// Profit if each sells at its list price (Coflnet's target until listed),
    /// after all fees. Not realised.
    pub expected_profit: i64,
    /// Unsold items without a known buy price; in none of the sums above.
    pub unknown_cost_items: u32,
}

/// A booked sale.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectReport {
    pub item: String,
    /// Coins received, after the claim tax.
    pub coins: u64,
    pub fees: u64,
    pub cost: Option<u64>,
    /// None when the buy price is unknown.
    pub profit: Option<i64>,
}

/// Lots in purchase order plus the session totals. Pure data: the module-level
/// functions wrap one shared instance.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Ledger {
    #[serde(default)]
    lots: Vec<AhLot>,
    #[serde(default)]
    session: SessionStats,
}

impl Ledger {
    fn buy(&mut self, name: &str, price: u64, target: Option<u64>, now: u64) {
        self.lots.push(AhLot {
            name: name.trim().to_string(),
            cost: Some(price),
            target: target.filter(|t| *t > 0),
            touched_unix: now,
            ..AhLot::default()
        });
    }

    /// Oldest copy of `key` that satisfies `pred`.
    fn find(&self, key: &str, pred: impl Fn(&AhLot) -> bool) -> Option<usize> {
        self.lots
            .iter()
            .position(|l| pred(l) && item_key(&l.name) == key)
    }

    fn highest_cost(&self, name: &str) -> Option<u64> {
        let key = item_key(name);
        let costs: Option<Vec<u64>> = self
            .lots
            .iter()
            .filter(|l| item_key(&l.name) == key)
            .map(|l| l.cost)
            .collect();
        costs?.into_iter().max()
    }

    /// The copy in the inventory whose expected price is closest to `price`, the
    /// oldest on a tie. Copies of one item can differ a lot in value (enchants).
    fn unlisted_lot(&self, key: &str, price: u64) -> Option<usize> {
        self.lots
            .iter()
            .enumerate()
            .filter(|(_, l)| l.listed_price.is_none() && item_key(&l.name) == key)
            .min_by_key(|(_, l)| l.target.map_or(price, |t| t.abs_diff(price)))
            .map(|(i, _)| i)
    }

    /// Add one listing's fee. It belongs to the best fitting copy in the
    /// inventory; when every copy looks listed, the oldest came back unnoticed.
    fn list(&mut self, name: &str, price: u64, now: u64) {
        let key = item_key(name);
        let found = self
            .unlisted_lot(&key, price)
            .or_else(|| self.find(&key, |_| true));
        let i = match found {
            Some(i) => i,
            None => {
                self.lots.push(AhLot {
                    name: name.trim().to_string(),
                    ..AhLot::default()
                });
                self.lots.len() - 1
            }
        };
        let lot = &mut self.lots[i];
        lot.fees += listing_fee(price);
        lot.listed_price = Some(price);
        lot.touched_unix = now;
    }

    /// The item is back in the inventory. Returns whether a lot changed.
    fn unlist(&mut self, name: &str) -> bool {
        let key = item_key(name);
        match self.find(&key, |l| l.listed_price.is_some()) {
            Some(i) => {
                let lot = &mut self.lots[i];
                lot.target = lot.listed_price.take();
                true
            }
            None => false,
        }
    }

    /// The copy a sale that paid `coins` belongs to: the listing at that price,
    /// else the oldest listed copy, else the oldest one.
    fn sold_lot(&self, key: &str, coins: u64) -> Option<usize> {
        // Rounding only; two listings of one item 0.1% apart cost the same.
        let slack = coins / 1000 + 2;
        self.find(key, |l| {
            l.listed_price
                .is_some_and(|p| after_claim_tax(p).abs_diff(coins) <= slack)
        })
        .or_else(|| self.find(key, |l| l.listed_price.is_some()))
        .or_else(|| self.find(key, |_| true))
    }

    /// Close the lot of a sale and add it to the session.
    fn collect(&mut self, name: &str, coins: u64) -> CollectReport {
        let lot = self
            .sold_lot(&item_key(name), coins)
            .map(|i| self.lots.remove(i))
            .unwrap_or_default();
        let after_fees = coins as i64 - lot.fees as i64;
        let profit = lot.cost.map(|c| after_fees - c as i64);
        let s = &mut self.session;
        match profit {
            Some(p) => {
                s.realised_profit += p;
                s.sales += 1;
                if p >= 0 {
                    s.wins += 1;
                } else {
                    s.losses += 1;
                }
            }
            None => {
                s.unknown_cost_sales += 1;
                s.unknown_cost_proceeds += after_fees;
            }
        }
        CollectReport {
            item: name.trim().to_string(),
            coins,
            fees: lot.fees,
            cost: lot.cost,
            profit,
        }
    }

    fn held(&self) -> HeldSummary {
        let mut h = HeldSummary::default();
        for lot in &self.lots {
            let Some(cost) = lot.cost else {
                h.unknown_cost_items += 1;
                continue;
            };
            h.items += 1;
            h.cost += cost;
            h.fees_paid += lot.fees;
            let payout = match (lot.listed_price, lot.target) {
                (Some(p), _) => after_claim_tax(p) as i64,
                (None, Some(t)) => after_claim_tax(t) as i64 - listing_fee(t) as i64,
                // No price to go by: count it at cost.
                (None, None) => cost as i64,
            };
            h.expected_profit += payout - cost as i64 - lot.fees as i64;
        }
        h
    }

    fn prune(&mut self, now: u64) {
        self.lots.retain_mut(|l| {
            if l.touched_unix == 0 {
                // Hand-written entry without a date.
                l.touched_unix = now;
            }
            now.saturating_sub(l.touched_unix) <= MAX_LOT_AGE_SECS
        });
    }
}

// ── Shared instance ─────────────────────────────────────────────────────────

static LEDGER: Lazy<Mutex<Ledger>> = Lazy::new(|| Mutex::new(load()));
/// Memory is ahead of the file.
static DIRTY: AtomicBool = AtomicBool::new(false);
/// One writer at a time, so an older snapshot can't land over a newer one.
static WRITE_LOCK: Mutex<()> = parking_lot::const_mutex(());
/// Name from the last "BIN Auction started for X!".
static LISTED_NAME: Mutex<Option<(String, Instant)>> = parking_lot::const_mutex(None);

/// Thread that writes the file; `unpark` it after a change.
static WRITER: Lazy<Option<std::thread::Thread>> = Lazy::new(|| {
    std::thread::Builder::new()
        .name("ah-ledger".to_string())
        .spawn(writer_loop)
        .map(|handle| handle.thread().clone())
        .map_err(|e| warn!("[AhLedger] No writer thread: {}", e))
        .ok()
});

fn writer_loop() {
    loop {
        flush();
        std::thread::park();
    }
}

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
                    "[AhLedger] {} is unreadable ({}), starting empty",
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
    let held = ledger.held();
    info!(
        "[AhLedger] Loaded {} unsold items, {} coins at cost ({} more with unknown cost)",
        held.items, held.cost, held.unknown_cost_items
    );
    ledger
}

fn mark_dirty() {
    DIRTY.store(true, Ordering::Release);
    if let Some(thread) = &*WRITER {
        thread.unpark();
    }
}

/// Write pending changes now. Called by the writer thread, once a minute and
/// before the process exits or restarts.
pub fn flush() {
    let _writing = WRITE_LOCK.lock();
    if !DIRTY.swap(false, Ordering::AcqRel) {
        return;
    }
    let Some(path) = ledger_path() else {
        return;
    };
    let snapshot = LEDGER.lock().clone();
    let json = match serde_json::to_string_pretty(&snapshot) {
        Ok(j) => j,
        Err(e) => {
            warn!("[AhLedger] Failed to serialize: {}", e);
            return;
        }
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, &path)) {
        warn!("[AhLedger] Failed to write {}: {}", path.display(), e);
        // Tried again at the next flush.
        DIRTY.store(true, Ordering::Release);
    }
}

/// Load the ledger at startup. `resume` keeps the session totals of the last
/// run, otherwise they start at 0; unsold items are kept either way. Returns the
/// session's realised profit.
pub fn begin_session(resume: bool) -> i64 {
    let realised = {
        let mut ledger = LEDGER.lock();
        if !resume {
            ledger.session = SessionStats::default();
        }
        ledger.session.realised_profit
    };
    mark_dirty();
    realised
}

/// An auction was bought.
pub fn record_buy(name: &str, price: u64, target: Option<u64>) {
    LEDGER.lock().buy(name, price, target, now_unix());
    mark_dirty();
}

/// A listing (or relist) went up at `price`. The name in Hypixel's "BIN Auction
/// started" line wins over `name`, which can be Coflnet's abbreviated spelling.
pub fn record_listing(name: &str, price: u64) {
    let hypixel_name = LISTED_NAME.lock().take();
    let name = match &hypixel_name {
        Some((n, at)) if at.elapsed() < LISTED_NAME_TTL => n.as_str(),
        _ => name,
    };
    LEDGER.lock().list(name, price, now_unix());
    mark_dirty();
}

/// Feed one colour-stripped chat line. Returns the booked sale for a "You
/// collected" line.
pub fn observe_chat_line(clean: &str) -> Option<CollectReport> {
    match parse_chat_line(clean)? {
        AhChatLine::Collected { item, coins } => {
            let report = LEDGER.lock().collect(&item, coins);
            mark_dirty();
            Some(report)
        }
        AhChatLine::Listed { item } => {
            *LISTED_NAME.lock() = Some((item, Instant::now()));
            None
        }
        AhChatLine::Returned { item } => {
            let changed = LEDGER.lock().unlist(&item);
            if changed {
                mark_dirty();
            }
            None
        }
    }
}

/// `(profit, buy price)` an item just sold at `price` will book once collected,
/// None when its buy price is unknown.
pub fn preview_sale(name: &str, price: u64) -> Option<(i64, u64)> {
    let coins = after_claim_tax(price);
    let ledger = LEDGER.lock();
    let lot = &ledger.lots[ledger.sold_lot(&item_key(name), coins)?];
    let cost = lot.cost?;
    Some((coins as i64 - cost as i64 - lot.fees as i64, cost))
}

/// The highest buy price among the unsold copies of `name`. `None` when there
/// is none or one copy's buy price is unknown.
pub fn highest_open_cost(name: &str) -> Option<u64> {
    LEDGER.lock().highest_cost(name)
}

/// Realised totals of this session.
pub fn session_stats() -> SessionStats {
    LEDGER.lock().session
}

/// Unsold items and the profit expected from them.
pub fn held_summary() -> HeldSummary {
    LEDGER.lock().held()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_797_939_270;

    #[test]
    fn parses_real_lines() {
        assert_eq!(
            parse_chat_line("You collected 49,500,000 coins from selling Fabled Giant's Sword ✪✪ to [MVP+] SomePlayer in an auction!"),
            Some(AhChatLine::Collected {
                item: "Fabled Giant's Sword ✪✪".to_string(),
                coins: 49_500_000
            })
        );
        // Buyer without a rank, and " to " inside the item name.
        assert_eq!(
            parse_chat_line(
                "You collected 4,950,000 coins from selling Key to Nowhere to SomePlayer in an auction!"
            ),
            Some(AhChatLine::Collected {
                item: "Key to Nowhere".to_string(),
                coins: 4_950_000
            })
        );
        assert_eq!(
            parse_chat_line("BIN Auction started for [Lvl 100] Jerry!"),
            Some(AhChatLine::Listed {
                item: "[Lvl 100] Jerry".to_string()
            })
        );
        assert_eq!(
            parse_chat_line("You canceled your auction for Midas' Sword!"),
            Some(AhChatLine::Returned {
                item: "Midas' Sword".to_string()
            })
        );
        assert_eq!(
            parse_chat_line("You claimed Midas' Sword back from your expired auction!"),
            Some(AhChatLine::Returned {
                item: "Midas' Sword".to_string()
            })
        );
        for other in [
            "[MVP+] Name: You collected 5 coins from selling X to Y in an auction!",
            "You claimed Rooted Blossom Belt from [MVP+] Someone's auction!",
            "You collected 12 coins!",
        ] {
            assert_eq!(parse_chat_line(other), None, "{other}");
        }
    }

    #[test]
    fn new_item_pricing_gets_the_dearest_copy_s_cost() {
        let mut l = Ledger::default();
        assert_eq!(l.highest_cost("Snowflake Dye"), None);
        l.buy("Snowflake Dye", 20_000_000, None, NOW);
        l.buy("Snowflake Dye", 26_000_000, None, NOW);
        l.buy("Holly Dye", 90_000_000, None, NOW);
        assert_eq!(l.highest_cost("§fSnowflake Dye"), Some(26_000_000));
        // Listed without a known buy.
        l.lots.push(AhLot {
            name: "Snowflake Dye".to_string(),
            ..AhLot::default()
        });
        assert_eq!(l.highest_cost("Snowflake Dye"), None);
    }

    #[test]
    fn key_ignores_icons_and_keeps_stars() {
        assert_eq!(
            item_key("§6\u{e068} Ancient Maxor's Boots §6✪✪"),
            item_key("✿ Ancient Maxor's Boots ✪✪")
        );
        assert_ne!(item_key("Giant's Sword ✪✪"), item_key("Giant's Sword ✪✪✪"));
        assert_ne!(item_key("Hyperion ✪✪➊"), item_key("Hyperion ✪✪➋"));
    }

    #[test]
    fn realised_profit_has_every_fee() {
        let mut l = Ledger::default();
        l.buy("Midas' Sword", 9_000_000, Some(24_000_000), NOW);
        l.list("Midas' Sword", 20_000_000, NOW); // fee 400,000
        assert!(l.unlist("Midas' Sword"));
        l.list("Midas' Sword", 18_000_000, NOW); // fee 360,000
        let r = l.collect("Midas' Sword", 17_820_000); // 18M − 1%
        assert_eq!(r.fees, 760_000);
        assert_eq!(r.profit, Some(17_820_000 - 9_000_000 - 760_000));
        assert_eq!(l.session.realised_profit, 8_060_000);
        assert_eq!((l.session.sales, l.session.wins), (1, 1));
        assert!(l.lots.is_empty());
    }

    #[test]
    fn two_copies_are_matched_by_list_price() {
        let mut l = Ledger::default();
        l.buy("Snowflake Dye", 20_000_000, None, NOW);
        l.buy("Snowflake Dye", 26_000_000, None, NOW + 1);
        l.list("Snowflake Dye", 30_000_000, NOW + 2);
        l.list("Snowflake Dye", 35_000_000, NOW + 3);
        // The second copy sells first.
        let r = l.collect("Snowflake Dye", after_claim_tax(35_000_000));
        assert_eq!(r.cost, Some(26_000_000));
        assert_eq!(r.fees, 700_000);
        let r = l.collect("Snowflake Dye", after_claim_tax(30_000_000));
        assert_eq!(r.cost, Some(20_000_000));
        assert_eq!(l.session.sales, 2);
        // A third sale has no lot left.
        assert_eq!(l.collect("Snowflake Dye", 1_000_000).profit, None);
    }

    #[test]
    fn a_listing_goes_to_the_copy_it_fits() {
        // Three copies of one item, bought and listed at different prices.
        let mut l = Ledger::default();
        l.buy("Chopper", 20_000_000, Some(30_000_000), NOW);
        l.buy("Chopper", 35_000_000, Some(57_000_000), NOW + 1);
        l.buy("Chopper", 15_000_000, Some(21_300_000), NOW + 2);
        l.list("Chopper", 56_200_000, NOW + 3);
        l.list("Chopper", 21_100_000, NOW + 4);
        let r = l.collect("Chopper", after_claim_tax(21_100_000));
        assert_eq!(r.cost, Some(15_000_000));
        // The cancelled copy is found again by its last price.
        assert!(l.unlist("Chopper"));
        l.list("Chopper", 53_400_000, NOW + 5);
        let r = l.collect("Chopper", after_claim_tax(53_400_000));
        assert_eq!(r.cost, Some(35_000_000));
    }

    #[test]
    fn unknown_cost_is_never_profit() {
        let mut l = Ledger::default();
        l.list("Rooted Peony Belt", 8_000_000, NOW); // fee 80,000
        assert_eq!(l.held().unknown_cost_items, 1);
        assert_eq!(l.held().expected_profit, 0);
        let r = l.collect("Rooted Peony Belt", 7_920_000);
        assert_eq!(r.profit, None);
        assert_eq!(l.session.realised_profit, 0);
        assert_eq!(l.session.sales, 0);
        assert_eq!(l.session.unknown_cost_sales, 1);
        assert_eq!(l.session.unknown_cost_proceeds, 7_840_000);
    }

    #[test]
    fn held_items_are_expected_not_realised() {
        let mut l = Ledger::default();
        l.buy("A", 10_000_000, Some(20_000_000), NOW); // unlisted: target
        l.buy("B", 10_000_000, Some(50_000_000), NOW);
        l.list("B", 30_000_000, NOW); // listed: list price
        l.buy("C", 5_000_000, None, NOW); // no price: at cost
        let h = l.held();
        assert_eq!((h.items, h.cost, h.fees_paid), (3, 25_000_000, 600_000));
        let a = 19_800_000 - 400_000 - 10_000_000;
        let b = 29_700_000 - 600_000 - 10_000_000;
        assert_eq!(h.expected_profit, a + b);
        assert_eq!(l.session, SessionStats::default());
    }

    #[test]
    fn survives_a_restart_and_prunes_old_lots() {
        let mut l = Ledger::default();
        l.buy("Withered Hyperion ✪✪✪✪✪", 800_000_000, None, NOW);
        l.list("Withered Hyperion ✪✪✪✪✪", 900_000_000, NOW);
        l.session.realised_profit = -5;
        let json = serde_json::to_string(&l).unwrap();
        let mut back: Ledger = serde_json::from_str(&json).unwrap();
        assert_eq!(back.lots, l.lots);
        assert_eq!(back.session, l.session);
        back.prune(NOW + MAX_LOT_AGE_SECS);
        assert_eq!(back.lots.len(), 1);
        back.prune(NOW + MAX_LOT_AGE_SECS + 1);
        assert!(back.lots.is_empty());
        // Hand-written files may leave fields out.
        let mut seeded: Ledger =
            serde_json::from_str(r#"{"lots":[{"name":"X","cost":5}]}"#).unwrap();
        seeded.prune(NOW);
        assert_eq!(seeded.lots[0].cost, Some(5));
    }
}

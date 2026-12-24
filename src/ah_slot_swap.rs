//! Swap a stale listing out of a full auction house for a fresh flip.
//!
//! With a small slot limit the AH is often full. Fresh flips then wait in the
//! inventory while listings that were already relisted, which earn far less per
//! slot-hour than first listings, keep their slots.
//!
//! When a fresh flip (never listed since it was bought, estimated profit at
//! least `ah_slot_swap_flip_profit`) is waiting because the AH is full, the
//! bot cancels the worst active listing and lists the flip in its slot. The
//! cancelled item goes back to the inventory and the normal flow (Coflnet's
//! sellinventory) lists it again when a slot frees.
//!
//! The worst listing is one that:
//! - went up 3+ times since the buy (relisted at least twice), or
//! - sits at the loss floor (5% loss after fees), or
//! - is a slow category (runes, accessories, armor) unsold for 12 h+.
//!
//! Ranked in that order (relisted / floor first), then by time unsold.
//! Listings younger than 2 h are never cancelled (their fee was just paid).
//! The caller does at most one swap per few minutes, never during the AH
//! flip window, and only with an empty command queue so AH buys go first.

use once_cell::sync::Lazy;
use parking_lot::Mutex;

/// A listing younger than this is never cancelled.
pub const MIN_LISTED_SECS: u64 = 2 * 3600;
/// Slow-category listings qualify after this long unsold.
pub const SLOW_UNSOLD_SECS: u64 = 12 * 3600;
/// Listings at most this many distinct prices since the buy are not
/// "relisted"; above it they are (listed 3+ times = relisted twice).
pub const RELISTED_LISTINGS: usize = 3;
/// A waiting flip is forgotten after this long.
const WAITING_TTL_MS: i64 = 24 * 3_600_000;
/// A victim whose cancel was attempted is skipped for this long.
const VICTIM_RETRY_MS: i64 = 60 * 60 * 1000;

/// A flip the bot tried to list while the AH was full.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitingListing {
    pub item_name: String,
    pub starting_bid: u64,
    pub duration_hours: u64,
    pub item_id: Option<String>,
    pub noted_at_ms: i64,
}

static WAITING: Lazy<Mutex<Vec<WaitingListing>>> = Lazy::new(Default::default);
/// (normalized name, bid, attempted at ms) of recent cancels.
static RECENT_VICTIMS: Lazy<Mutex<Vec<(String, u64, i64)>>> = Lazy::new(Default::default);
static LAST_SWAP_MS: Lazy<Mutex<i64>> = Lazy::new(Default::default);

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn norm(name: &str) -> String {
    crate::auction_ownership::normalize_item_name(name)
}

/// Remember a single-item listing that could not go up because the AH was
/// full. Replaces an older entry for the same item.
pub fn note_waiting(
    item_name: &str,
    starting_bid: u64,
    duration_hours: u64,
    item_id: Option<String>,
) {
    if item_name.trim().is_empty() || starting_bid == 0 {
        return;
    }
    let now = now_ms();
    let key = norm(item_name);
    let mut w = WAITING.lock();
    w.retain(|x| norm(&x.item_name) != key && now - x.noted_at_ms < WAITING_TTL_MS);
    if w.len() < 40 {
        w.push(WaitingListing {
            item_name: crate::utils::remove_minecraft_colors(item_name)
                .trim()
                .to_string(),
            starting_bid,
            duration_hours,
            item_id,
            noted_at_ms: now,
        });
    }
}

/// Flips currently waiting for a slot (oldest first).
pub fn waiting() -> Vec<WaitingListing> {
    let now = now_ms();
    let mut w = WAITING.lock();
    w.retain(|x| now - x.noted_at_ms < WAITING_TTL_MS);
    w.clone()
}

/// Drop a waiting flip (listed, gone from the inventory, or swapped in).
pub fn forget_waiting(item_name: &str) {
    let key = norm(item_name);
    WAITING.lock().retain(|x| norm(&x.item_name) != key);
}

/// Whether the swap cooldown has passed.
pub fn swap_allowed(cooldown_secs: u64) -> bool {
    now_ms() - *LAST_SWAP_MS.lock() >= cooldown_secs as i64 * 1000
}

/// Record a swap: starts the cooldown and keeps the victim from being
/// picked again for an hour (in case its cancel didn't go through).
pub fn note_swap(victim_name: &str, victim_bid: u64) {
    let now = now_ms();
    *LAST_SWAP_MS.lock() = now;
    let mut v = RECENT_VICTIMS.lock();
    v.retain(|(_, _, at)| now - at < VICTIM_RETRY_MS);
    v.push((norm(victim_name), victim_bid, now));
}

fn recently_attempted(name: &str, bid: u64, now: i64) -> bool {
    let key = norm(name);
    RECENT_VICTIMS
        .lock()
        .iter()
        .any(|(n, b, at)| *n == key && *b == bid && now - at < VICTIM_RETRY_MS)
}

/// Whether `name` was cancelled by a swap in the last hour. Such an item is
/// not a fresh flip, so it is never swapped back in.
pub fn was_swapped_out(name: &str) -> bool {
    let key = norm(name);
    let now = now_ms();
    RECENT_VICTIMS
        .lock()
        .iter()
        .any(|(n, _, at)| *n == key && now - at < VICTIM_RETRY_MS)
}

/// One active listing from the Manage Auctions snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveListing {
    pub item_name: String,
    pub starting_bid: u64,
    pub tag: Option<String>,
    pub lore: Vec<String>,
    pub buyable_at_ms: Option<i64>,
}

/// Active BIN listings in a Manage Auctions snapshot (the bot's cached
/// "My Auctions" JSON).
pub fn active_listings(my_auctions_json: &str) -> Vec<ActiveListing> {
    serde_json::from_str::<Vec<serde_json::Value>>(my_auctions_json)
        .unwrap_or_default()
        .iter()
        .filter(|a| a.get("status").and_then(|s| s.as_str()) == Some("active"))
        .filter(|a| a.get("bin").and_then(|b| b.as_bool()).unwrap_or(true))
        .filter_map(|a| {
            Some(ActiveListing {
                item_name: a.get("item_name")?.as_str()?.to_string(),
                starting_bid: a
                    .get("starting_bid")
                    .and_then(|v| v.as_u64())
                    .filter(|b| *b > 0)?,
                tag: a.get("tag").and_then(|t| t.as_str()).map(str::to_string),
                lore: a
                    .get("lore")
                    .and_then(|l| l.as_array())
                    .map(|l| {
                        l.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
                buyable_at_ms: a.get("buyable_at_ms").and_then(|v| v.as_i64()),
            })
        })
        .collect()
}

/// What the bot knows about one listing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ListingFacts {
    /// What the bot paid (flip tracker), if known.
    pub buy_price: Option<u64>,
    /// Seconds since the buy, if known.
    pub held_secs: Option<u64>,
    /// Distinct prices it was listed at since the buy (own listing history).
    pub listings_since_buy: usize,
    /// Seconds since this listing (at this price) went up, if known.
    pub listed_secs: Option<u64>,
}

/// BIN listing fee: 1% under 10M, 2% under 100M, 2.5% above.
pub fn listing_fee(price: u64) -> u64 {
    if price < 10_000_000 {
        price / 100
    } else if price < 100_000_000 {
        price * 2 / 100
    } else {
        price * 25 / 1000
    }
}

/// Coins a sale at `price` brings in after the listing fee and the 1%
/// claim tax on sales over 1M.
fn net(price: u64) -> u64 {
    let tax = if price > 1_000_000 { price / 100 } else { 0 };
    price.saturating_sub(listing_fee(price)).saturating_sub(tax)
}

/// The loss floor: the lowest price that still returns 95% of
/// `buy_price` after fees.
pub fn loss_floor(buy_price: u64) -> u64 {
    let want = buy_price as f64 * 0.95;
    let (mut lo, mut hi) = (buy_price as f64 * 0.9, buy_price as f64 * 1.3);
    for _ in 0..60 {
        let mid = (lo + hi) / 2.0;
        if net(mid as u64) as f64 >= want {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi.ceil() as u64
}

/// Runes, accessories and armor: the categories that held slots longest
/// (0.01–0.33M profit per slot-hour against 0.88–1.07M for weapons and pets).
pub fn is_slow_category(tag: Option<&str>, lore: &[String]) -> bool {
    if tag.is_some_and(|t| t.contains("RUNE")) {
        return true;
    }
    const SLOW: &[&str] = &[
        "ACCESSORY",
        "HATCESSORY",
        "HELMET",
        "CHESTPLATE",
        "LEGGINGS",
        "BOOTS",
    ];
    lore.iter()
        .rev()
        .map(|l| crate::utils::remove_minecraft_colors(l))
        .find(|l| !l.trim().is_empty())
        .is_some_and(|line| line.split_whitespace().any(|w| SLOW.contains(&w)))
}

/// The listing to cancel and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Victim {
    pub listing: ActiveListing,
    pub reason: String,
}

/// Why `l` may be swapped out, with its rank (lower first): 0 = relisted or
/// at the floor, 1 = slow category.
fn victim_reason(l: &ActiveListing, f: &ListingFacts) -> Option<(u8, String)> {
    if f.listed_secs.is_some_and(|s| s < MIN_LISTED_SECS) {
        return None;
    }
    if f.listings_since_buy >= RELISTED_LISTINGS {
        return Some((
            0,
            format!("listed {} times since the buy", f.listings_since_buy),
        ));
    }
    if let Some(buy) = f.buy_price.filter(|b| *b > 0) {
        if l.starting_bid <= loss_floor(buy) + loss_floor(buy) / 100 {
            return Some((0, "at the 5% loss floor".to_string()));
        }
    }
    let unsold = f.held_secs.or(f.listed_secs).unwrap_or(0);
    if unsold >= SLOW_UNSOLD_SECS && is_slow_category(l.tag.as_deref(), &l.lore) {
        return Some((1, format!("slow category, unsold {}h", unsold / 3600)));
    }
    None
}

/// The worst active listing to make room for `incoming` (never a listing of
/// the same item, one in its grace period, or one whose cancel was tried in
/// the last hour).
pub fn pick_victim(
    listings: &[ActiveListing],
    facts: impl Fn(&ActiveListing) -> ListingFacts,
    incoming: &str,
    now_ms: i64,
) -> Option<Victim> {
    let incoming = norm(incoming);
    listings
        .iter()
        .filter(|l| l.buyable_at_ms.is_none_or(|t| t <= now_ms))
        .filter(|l| norm(&l.item_name) != incoming)
        .filter(|l| !recently_attempted(&l.item_name, l.starting_bid, now_ms))
        .filter_map(|l| {
            let f = facts(l);
            let (rank, reason) = victim_reason(l, &f)?;
            let unsold = f.held_secs.or(f.listed_secs).unwrap_or(0);
            Some((rank, unsold, l, reason))
        })
        .min_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
        .map(|(_, _, l, reason)| Victim {
            listing: l.clone(),
            reason,
        })
}

/// A swap pays one extra listing fee for the cancelled item when it goes up
/// again, so the incoming flip must make at least `min_profit` and twice that
/// fee.
pub fn worth_swapping(flip_profit: i64, min_profit: u64, victim_bid: u64) -> bool {
    min_profit > 0
        && flip_profit >= min_profit as i64
        && flip_profit >= 2 * listing_fee(victim_bid) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(name: &str, bid: u64, tag: &str, rarity_line: &str) -> ActiveListing {
        ActiveListing {
            item_name: name.to_string(),
            starting_bid: bid,
            tag: Some(tag.to_string()),
            lore: vec!["§7stuff".to_string(), rarity_line.to_string()],
            buyable_at_ms: None,
        }
    }

    #[test]
    fn floor_matches_the_relist_service() {
        // Floor for a 30M buy: net(p) >= 28.5M with 2% fee + 1% tax.
        let f = loss_floor(30_000_000);
        assert!(f > 29_380_000 && f < 29_390_000, "{f}");
        assert!(net(f) as f64 >= 28_500_000.0);
    }

    #[test]
    fn slow_categories() {
        let l = |s: &str| vec![s.to_string()];
        assert!(is_slow_category(Some("RUNE"), &[]));
        assert!(is_slow_category(None, &l("§6§lLEGENDARY ACCESSORY")));
        assert!(is_slow_category(
            None,
            &l("§d§l§ka§r §d§lMYTHIC CHESTPLATE §d§l§ka")
        ));
        assert!(!is_slow_category(None, &l("§6§lLEGENDARY DUNGEON SWORD")));
        assert!(!is_slow_category(
            Some("PET_BABY_YETI"),
            &l("§6§lLEGENDARY")
        ));
    }

    #[test]
    fn relisted_and_floor_listings_go_first_then_longest_unsold() {
        let now = 10_000_000_000;
        let ls = vec![
            listing("Fresh Sword", 50_000_000, "SWORD_A", "§6§lLEGENDARY SWORD"),
            listing("Old Helmet", 20_000_000, "HELM", "§5§lEPIC HELMET"),
            listing("Relisted Ring", 10_000_000, "RING", "§5§lEPIC ACCESSORY"),
            listing("Floor Pet", 9_000_000, "PET_X", "§6§lLEGENDARY"),
        ];
        let facts = |l: &ActiveListing| match l.item_name.as_str() {
            "Fresh Sword" => ListingFacts {
                buy_price: Some(40_000_000),
                held_secs: Some(30 * 3600),
                listings_since_buy: 1,
                listed_secs: Some(30 * 3600),
            },
            "Old Helmet" => ListingFacts {
                held_secs: Some(40 * 3600),
                listings_since_buy: 1,
                ..Default::default()
            },
            "Relisted Ring" => ListingFacts {
                held_secs: Some(20 * 3600),
                listings_since_buy: 3,
                listed_secs: Some(3 * 3600),
                ..Default::default()
            },
            _ => ListingFacts {
                buy_price: Some(9_300_000),
                held_secs: Some(25 * 3600),
                listings_since_buy: 2,
                listed_secs: Some(5 * 3600),
            },
        };
        // Floor Pet (rank 0, 25 h) beats Relisted Ring (rank 0, 20 h) beats
        // Old Helmet (rank 1); Fresh Sword is not a candidate.
        let v = pick_victim(&ls, facts, "New Flip", now).unwrap();
        assert_eq!(v.listing.item_name, "Floor Pet");
        assert_eq!(v.reason, "at the 5% loss floor");
        let only_slow = &ls[..2];
        let v = pick_victim(only_slow, facts, "New Flip", now).unwrap();
        assert_eq!(v.listing.item_name, "Old Helmet");
        assert!(pick_victim(&ls[..1], facts, "New Flip", now).is_none());
    }

    #[test]
    fn young_grace_and_same_item_listings_are_kept() {
        let now = 10_000_000_000;
        let mut grace = listing("Ring A", 10_000_000, "RING", "§5§lEPIC ACCESSORY");
        grace.buyable_at_ms = Some(now + 5_000);
        let young = listing("Ring B", 10_000_000, "RING", "§5§lEPIC ACCESSORY");
        let same = listing("New Flip", 10_000_000, "RING", "§5§lEPIC ACCESSORY");
        let facts = |l: &ActiveListing| ListingFacts {
            listings_since_buy: 5,
            listed_secs: Some(if l.item_name == "Ring B" {
                600
            } else {
                10 * 3600
            }),
            ..Default::default()
        };
        assert!(pick_victim(&[grace, young, same], facts, "New Flip", now).is_none());
    }

    #[test]
    fn swap_needs_profit_over_the_extra_fee() {
        assert!(worth_swapping(6_000_000, 5_000_000, 60_000_000));
        assert!(!worth_swapping(4_000_000, 5_000_000, 1_000_000));
        // Victim relist fee 3M (120M listing): 5M profit is not twice that.
        assert!(!worth_swapping(5_000_000, 5_000_000, 120_000_000));
        assert!(!worth_swapping(50_000_000, 0, 1_000_000));
    }

    #[test]
    fn snapshot_parsing_keeps_active_bins() {
        let json = serde_json::json!([
            {"item_name": "A", "status": "active", "bin": true, "starting_bid": 5, "tag": "X", "lore": ["§5§lEPIC"]},
            {"item_name": "B", "status": "sold", "bin": true, "starting_bid": 5},
            {"item_name": "C", "status": "active", "bin": false, "starting_bid": 5},
            {"item_name": "D", "status": "active", "bin": true, "starting_bid": 0}
        ])
        .to_string();
        let ls = active_listings(&json);
        assert_eq!(ls.len(), 1);
        assert_eq!(ls[0].item_name, "A");
        assert_eq!(ls[0].lore, vec!["§5§lEPIC".to_string()]);
    }

    #[test]
    fn waiting_list_dedupes_by_item() {
        note_waiting("§6Test Swap Item", 10, 24, None);
        note_waiting("Test Swap Item", 12, 48, None);
        let w: Vec<_> = waiting()
            .into_iter()
            .filter(|x| x.item_name == "Test Swap Item")
            .collect();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].starting_bid, 12);
        forget_waiting("Test Swap Item");
        assert!(waiting().iter().all(|x| x.item_name != "Test Swap Item"));
    }
}

//! Listing price for items that are new to the game: a few percent under the
//! current lowest BIN instead of Coflnet's median-based price.
//!
//! Items from a fresh update lose value for weeks as players unlock them (the
//! Oxidized Pocket Lightning Rod lost about 40% in its first nine days), so a
//! median of past sales sits
//! above what anyone pays now and the listing never sells. Data comes from
//! Coflnet's public, keyless API: the first day in an item's price history
//! gives its age, the active BIN list gives the lowest price.
//!
//! The same lookup also guards every other listing against going up under
//! the market ([`raise_to_market`]): Coflnet prices from median sales, which
//! lag a rising market, and a listing under the market is bought
//! within 5 minutes, usually by another sniper. When the cheapest comparable
//! BIN (same tag, rarity, stars and pet level) is above Coflnet's price, the
//! listing goes up 1% under it instead, at most 10% above Coflnet's price.
//! It only ever raises Coflnet's price.
//!
//! The lowest BIN is often one odd listing, so recent sales are checked too
//! ([`sold_median`]): an item goes up at least 2% under their median, at most
//! 15% above Coflnet's price. Identical goods (dyes) that Coflnet prices over
//! 1.1x that median go down to it.

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

const API: &str = "https://sky.coflnet.com/api";
const TIMEOUT: Duration = Duration::from_secs(6);

/// Item tag → unix time of its first day of recorded sales.
static FIRST_SEEN: Lazy<Mutex<HashMap<String, i64>>> = Lazy::new(Default::default);
/// Our own player UUID without dashes, to skip our own listings.
static OWN_UUID: Lazy<Mutex<Option<String>>> = Lazy::new(Default::default);
/// Earliest time the next Coflnet request may go out (at most one a second,
/// even when Coflnet sends a burst of createAuction).
static NEXT_REQUEST: Lazy<Mutex<Instant>> = Lazy::new(|| Mutex::new(Instant::now()));

/// How far under the cheapest comparable BIN a listing goes (%).
pub const COMPARABLE_UNDERCUT_PERCENT: f64 = 1.0;
/// The comparable-BIN rule never lists more than this far above Coflnet (%).
pub const COMPARABLE_MAX_RAISE_PERCENT: u64 = 10;

/// Wait for this module's turn to call Coflnet (≤ 1 request a second).
async fn pace() {
    pace_within(Duration::MAX).await;
}

/// [`pace`], but gives up at once (`false`) when the turn is more than `max`
/// away.
async fn pace_within(max: Duration) -> bool {
    let wait = {
        let mut next = NEXT_REQUEST.lock();
        let now = Instant::now();
        let at = (*next).max(now);
        let wait = at - now;
        if wait > max {
            return false;
        }
        *next = at + Duration::from_millis(1_100);
        wait
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
    true
}

fn client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .user_agent("frikadellen-baf")
        .build()
        .ok()
}

/// Whether the item's lowest BIN is a fair reference for this exact item.
/// Levelled pets and starred (dungeon-upgraded) items vary too much within
/// one tag.
pub fn lbin_applies(item_name: &str) -> bool {
    !item_name.contains("[Lvl") && !item_name.contains('✪')
}

/// Unix time of the first day in a price-history response.
fn first_day(history: &serde_json::Value) -> Option<i64> {
    let time = history.as_array()?.first()?.get("time")?.as_str()?;
    let day = chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S").ok()?;
    Some(day.and_utc().timestamp())
}

/// Lowest active BIN of a single item not listed by `own_uuid`.
fn lowest_foreign_bin(auctions: &serde_json::Value, own_uuid: Option<&str>) -> Option<u64> {
    auctions
        .as_array()?
        .iter()
        .filter(|a| a.get("bin").and_then(|b| b.as_bool()).unwrap_or(true))
        .filter(|a| a.get("count").and_then(|c| c.as_u64()).unwrap_or(1) == 1)
        .filter(|a| {
            let seller = a
                .get("auctioneerId")
                .and_then(|v| v.as_str())
                .map(|s| s.replace('-', ""));
            own_uuid.is_none() || seller.as_deref() != own_uuid
        })
        .filter_map(|a| a.get("startingBid").and_then(|v| v.as_u64()))
        .filter(|p| *p > 0)
        .min()
}

/// BIN listing fee: 1% under 10M, 2% under 100M, 2.5% above.
fn listing_fee(price: u64) -> u64 {
    if price < 10_000_000 {
        price / 100
    } else if price < 100_000_000 {
        price * 2 / 100
    } else {
        price * 25 / 1000
    }
}

/// Lowest price that still covers the buy price, the listing fee and the
/// 1% claim tax on sales over 1M.
pub fn break_even_price(buy_price: u64) -> u64 {
    proceeds_at_least(buy_price)
}

/// Lowest price whose proceeds after the listing fee and the 1% claim tax
/// (sales over 1M) are about `wanted`.
fn proceeds_at_least(wanted: u64) -> u64 {
    let mut price = wanted;
    for _ in 0..4 {
        let fee = listing_fee(price);
        let tax = if price > 1_000_000 { price / 100 } else { 0 };
        price = wanted + fee + tax;
    }
    price
}

/// The loss cap for a listing: at most this many percent of the buy
/// price lost after fees.
pub const MAX_LOSS_PERCENT: u64 = 5;
/// ... unless the item crashed: its lowest BIN is more than this many
/// percent under the buy price (an update made it cheaper), and then it is
/// sold at the market's price instead of sitting unsold.
pub const CRASH_PERCENT: u64 = 20;

/// Lowest listing price that loses at most [`MAX_LOSS_PERCENT`] of
/// `buy_price` after the listing fee and the claim tax.
pub fn max_loss_floor(buy_price: u64) -> u64 {
    proceeds_at_least(buy_price - buy_price * MAX_LOSS_PERCENT / 100)
}

/// Whether a price is more than [`CRASH_PERCENT`] under the buy price.
pub fn crashed(lbin: u64, buy_price: u64) -> bool {
    (lbin as u128) * 100 < (buy_price as u128) * (100 - CRASH_PERCENT) as u128
}

/// Whether an item lost its value since the buy: its lowest comparable BIN is
/// [`crashed`]. The BIN only lifts the loss floor. The item
/// is then listed at Coflnet's price, which knows its enchants and upgrades,
/// so a cheap bare copy can't drag an upgraded one down to its own price.
pub fn crash_confirmed(buy_price: u64, lbin: Option<u64>) -> bool {
    lbin.is_some_and(|l| crashed(l, buy_price))
}

/// Listing price under the loss cap: Coflnet's `price`, raised to
/// [`max_loss_floor`], except when `lbin` (if known) shows the item crashed
/// ([`crash_confirmed`]); then Coflnet's price as it is.
pub fn unprofitable_flip_price(price: u64, buy_price: u64, lbin: Option<u64>) -> u64 {
    if crash_confirmed(buy_price, lbin) {
        price
    } else {
        price.max(max_loss_floor(buy_price))
    }
}

/// `lbin` minus `undercut_percent`, rounded down to a tidy number the way
/// players price (to 1,000 over 1M, else to 10), never below `floor`.
pub fn undercut_price(lbin: u64, undercut_percent: f64, floor: u64) -> u64 {
    let raw = (lbin as f64 * (1.0 - undercut_percent / 100.0)).floor() as u64;
    let step = if raw > 1_000_000 { 1_000 } else { 10 };
    let tidy = raw / step * step;
    tidy.max(floor)
}

async fn own_uuid(client: &reqwest::Client, ingame_name: &str) -> Option<String> {
    if let Some(uuid) = OWN_UUID.lock().clone() {
        return Some(uuid);
    }
    let url = format!(
        "https://api.mojang.com/users/profiles/minecraft/{}",
        ingame_name
    );
    let json: serde_json::Value = client.get(&url).send().await.ok()?.json().await.ok()?;
    let id = json.get("id")?.as_str()?.to_string();
    *OWN_UUID.lock() = Some(id.clone());
    Some(id)
}

async fn age_days(client: &reqwest::Client, tag: &str) -> Option<i64> {
    let cached = FIRST_SEEN.lock().get(tag).copied();
    let first = match cached {
        Some(t) => t,
        None => {
            let url = format!("{}/item/price/{}/history/full", API, tag);
            let json: serde_json::Value = client.get(&url).send().await.ok()?.json().await.ok()?;
            let t = first_day(&json)?;
            FIRST_SEEN.lock().insert(tag.to_string(), t);
            t
        }
    };
    Some((chrono::Utc::now().timestamp() - first) / 86_400)
}

/// For an item at most `max_age_days` old, its lowest BIN from other sellers
/// and its age in days. `None` when the item is older or anything fails, in
/// which case the caller keeps Coflnet's price.
pub async fn new_item_lbin(tag: &str, ingame_name: &str, max_age_days: u64) -> Option<(u64, i64)> {
    if tag.is_empty() || !tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let client = client()?;
    if !FIRST_SEEN.lock().contains_key(tag) {
        pace().await;
    }
    let age = age_days(&client, tag).await?;
    if age > max_age_days as i64 {
        return None;
    }
    Some((foreign_lbin(&client, tag, ingame_name).await?, age))
}

/// The lowest BIN of a single item of `tag` from other sellers, any age.
/// `None` when anything fails.
pub async fn lowest_bin(tag: &str, ingame_name: &str) -> Option<u64> {
    if tag.is_empty() || !tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let client = client()?;
    foreign_lbin(&client, tag, ingame_name).await
}

async fn foreign_lbin(client: &reqwest::Client, tag: &str, ingame_name: &str) -> Option<u64> {
    let own = own_uuid(client, ingame_name).await;
    let url = format!("{}/auctions/tag/{}/active/bin", API, tag);
    pace().await;
    let json: serde_json::Value = client.get(&url).send().await.ok()?.json().await.ok()?;
    lowest_foreign_bin(&json, own.as_deref())
}

// ── Comparable-BIN check for every listing ──────────────────

/// What makes two listings of one tag the same item for pricing: dungeon
/// stars, master stars, pet level and a pet skin (✦).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Variant {
    stars: usize,
    master_stars: u32,
    pet_level: Option<u32>,
    skinned: bool,
}

impl Variant {
    fn of(name: &str) -> Self {
        let name = crate::utils::remove_minecraft_colors(name);
        let master_stars = name
            .chars()
            .filter_map(|c| match c {
                '➊' => Some(1),
                '➋' => Some(2),
                '➌' => Some(3),
                '➍' => Some(4),
                '➎' => Some(5),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let pet_level = name
            .split_once("[Lvl ")
            .and_then(|(_, rest)| rest.split_once(']'))
            .and_then(|(lvl, _)| lvl.trim().parse().ok());
        Variant {
            stars: name.matches('✪').count(),
            master_stars,
            pet_level,
            skinned: name.contains('✦'),
        }
    }
}

/// Tags whose items differ in ways the tag doesn't show (which enchant,
/// which potion, rune level, the price paid into a Midas weapon): their
/// lowest BIN says nothing about this one item.
fn tag_is_comparable(tag: &str) -> bool {
    const MIXED: &[&str] = &[
        "ENCHANTED_BOOK",
        "POTION",
        "SPLASH_POTION",
        "ATTRIBUTE_SHARD",
        "NEW_YEAR_CAKE",
        "NEW_YEAR_CAKE_BAG",
        "MIDAS_SWORD",
        "MIDAS_STAFF",
        "STARRED_MIDAS_SWORD",
        "STARRED_MIDAS_STAFF",
        "PET",
    ];
    !tag.is_empty()
        && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !MIXED.contains(&tag)
        && !tag.contains("RUNE")
}

/// Rarity of an item from its rarity lore line ("§6§lLEGENDARY SWORD",
/// "§d§l§ka§r §d§lMYTHIC CHESTPLATE §d§l§ka"), as Coflnet's `Rarity` filter
/// spells it. Only the last two non-empty lines are read.
pub fn rarity_from_lore(lore: &[String]) -> Option<&'static str> {
    const RARITIES: &[(&str, &str)] = &[
        ("VERY SPECIAL", "VERY_SPECIAL"),
        ("SPECIAL", "SPECIAL"),
        ("DIVINE", "DIVINE"),
        ("MYTHIC", "MYTHIC"),
        ("LEGENDARY", "LEGENDARY"),
        ("EPIC", "EPIC"),
        ("UNCOMMON", "UNCOMMON"),
        ("RARE", "RARE"),
        ("COMMON", "COMMON"),
    ];
    lore.iter()
        .rev()
        .map(|l| crate::utils::remove_minecraft_colors(l))
        .filter(|l| !l.trim().is_empty())
        .take(2)
        .find_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            RARITIES.iter().find_map(|(word, api)| {
                let parts: Vec<&str> = word.split(' ').collect();
                words
                    .windows(parts.len())
                    .any(|w| w == parts.as_slice())
                    .then_some(*api)
            })
        })
}

/// Tag and rarity of the single item at `slot` (mineflayer numbering) of
/// the cached inventory JSON, when the comparable-BIN check can price it.
/// Stacks, generic tags and items without a rarity line are left out.
pub fn comparable_inputs(inventory_json: &str, slot: u64) -> Option<(String, String)> {
    let inv: serde_json::Value = serde_json::from_str(inventory_json).ok()?;
    let item = inv.get("slots")?.as_array()?.get(slot as usize)?;
    if item.get("count").and_then(|c| c.as_u64()).unwrap_or(1) != 1 {
        return None;
    }
    let tag = item.get("tag")?.as_str()?;
    if !tag_is_comparable(tag) {
        return None;
    }
    let lore: Vec<String> = item
        .get("lore")?
        .as_array()?
        .iter()
        .filter_map(|l| l.as_str().map(str::to_string))
        .collect();
    let rarity = rarity_from_lore(&lore)?;
    Some((tag.to_string(), rarity.to_string()))
}

/// Cheapest single-item BIN not listed by `own_uuid` with the same rarity
/// and [`Variant`] as `want`.
fn lowest_comparable_bin(
    auctions: &serde_json::Value,
    own_uuid: Option<&str>,
    rarity: &str,
    want: &Variant,
) -> Option<u64> {
    let same: Vec<serde_json::Value> = auctions
        .as_array()?
        .iter()
        .filter(|a| {
            a.get("tier")
                .and_then(|t| t.as_str())
                .is_none_or(|t| t.eq_ignore_ascii_case(rarity))
        })
        .filter(|a| {
            a.get("itemName")
                .and_then(|n| n.as_str())
                .is_some_and(|n| Variant::of(n) == *want)
        })
        .cloned()
        .collect();
    lowest_foreign_bin(&serde_json::Value::Array(same), own_uuid)
}

/// Coflnet's price, raised to 1% under `comparable_lbin` when that is
/// higher, but never more than 10% above Coflnet's price. Never lower.
pub fn market_price(coflnet_price: u64, comparable_lbin: u64) -> u64 {
    let under = undercut_price(comparable_lbin, COMPARABLE_UNDERCUT_PERCENT, 0);
    let cap = coflnet_price.saturating_add(coflnet_price * COMPARABLE_MAX_RAISE_PERCENT / 100);
    under.min(cap).max(coflnet_price)
}

/// Lowest BIN of the same tag, rarity, stars, pet level and skin from other
/// sellers. `None` on master-starred items (Coflnet counts their stars its
/// own way) and on any failure.
pub async fn comparable_lbin(
    tag: &str,
    item_name: &str,
    rarity: &str,
    ingame_name: &str,
) -> Option<u64> {
    if !tag_is_comparable(tag) || !rarity.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
        return None;
    }
    let want = Variant::of(item_name);
    if want.master_stars > 0 {
        return None;
    }
    let client = client()?;
    let own = own_uuid(&client, ingame_name).await;
    let mut url = format!("{}/auctions/tag/{}/active/bin?Rarity={}", API, tag, rarity);
    if want.stars > 0 {
        url.push_str(&format!("&Stars={}", want.stars));
    }
    if let Some(level) = want.pet_level {
        url.push_str(&format!("&PetLevel={}", level));
    }
    pace().await;
    let json: serde_json::Value = client.get(&url).send().await.ok()?.json().await.ok()?;
    lowest_comparable_bin(&json, own.as_deref(), rarity, &want)
}

// ── Recent sales of the same item ───────────────────────────

/// Only sales this recent count.
const SOLD_WINDOW_SECS: i64 = 72 * 3600;
/// Fewer sales than this say nothing.
const SOLD_MIN_SALES: usize = 4;
/// How far under the median of recent sales a listing goes (%).
pub const SOLD_UNDERCUT_PERCENT: f64 = 2.0;
/// The sales rule never lists more than this far above Coflnet (%).
pub const SOLD_MAX_RAISE_PERCENT: u64 = 20;
/// ... and only acts when that is at least this far above Coflnet (%): smaller
/// raises cost slot time and earned nothing in a replay.
pub const SOLD_MIN_RAISE_PERCENT: u64 = 7;
/// From this Coflnet price up the sales rule is off: single upgrades are worth
/// too much there (a Hyperion with missing scrolls would have gone from 948M
/// to 1,083M).
pub const SOLD_MAX_PRICE: u64 = 100_000_000;
/// The whole request may take this long, then Coflnet's price stays.
const SOLD_TIMEOUT: Duration = Duration::from_secs(3);
/// Skip the sales check when the request's turn is further away than this
/// (many listings at once).
const SOLD_MAX_QUEUE: Duration = Duration::from_secs(10);
/// How long a tag's sales are reused.
const SOLD_CACHE_TTL: Duration = Duration::from_secs(300);

/// Upgrades worth real money on an item: name → level (1 when it has none).
type Upgrades = BTreeMap<String, u32>;

/// One sale from Coflnet's sold list of a tag.
#[derive(Debug, Clone)]
struct Sale {
    price: u64,
    /// Unix time it sold.
    end: i64,
    rarity: String,
    variant: Variant,
    uuid: Option<String>,
    upgrades: Upgrades,
}

/// When a tag's sales were fetched, and the sales.
type CachedSales = (Instant, Arc<Vec<Sale>>);
/// Item tag → its recent sales.
static SALES: Lazy<Mutex<HashMap<String, CachedSales>>> = Lazy::new(Default::default);

/// The costly upgrades among an item's flat attributes (Coflnet's
/// `flattenedNbt` spelling) and enchantments. Cheap ones (hot potato books,
/// FINE gems, enchants up to VI, kill counters) are left out.
fn costly_upgrades(
    attributes: &serde_json::Map<String, serde_json::Value>,
    enchantments: &[(String, u32)],
) -> Upgrades {
    const COUNTED: &[&str] = &[
        "rarity_upgrades",
        "is_shiny",
        "wood_singularity_count",
        "art_of_war_count",
        "divan_powder_coating",
        "ethermerge",
        "tuned_transmission",
        "jalapeno_count",
        "polarvoid",
    ];
    const PARTS: &[&str] = &[
        "power_ability_scroll",
        "skin",
        "dye_item",
        "drill_part_upgrade_module",
        "drill_part_fuel_tank",
        "drill_part_engine",
        "talisman_enrichment",
        "heldItem",
        "line.part",
        "hook.part",
        "sinker.part",
    ];
    // Enchants that level up by use, or whose top level is cheap.
    const CHEAP_ENCHANTS: &[&str] = &[
        "feather_falling",
        "infinite_quiver",
        "champion",
        "hecatomb",
        "compact",
        "expertise",
        "cultivating",
        "efficiency",
        "absorb",
    ];
    let number = |v: &serde_json::Value| match v {
        serde_json::Value::String(s) => s.parse::<f64>().unwrap_or(0.0),
        serde_json::Value::Bool(b) => f64::from(u8::from(*b)),
        other => other.as_f64().unwrap_or(0.0),
    };
    let mut out = Upgrades::new();
    for (key, value) in attributes {
        let text = value.as_str().unwrap_or("");
        if key == "hpc" {
            // Full of fuming potato books.
            if number(value) >= 15.0 {
                out.insert(key.clone(), 1);
            }
        } else if key == "upgrade_level" {
            // Names show at most five stars, crimson gear and lava rods have more.
            if number(value) > 5.0 {
                out.insert(key.clone(), number(value) as u32);
            }
        } else if COUNTED.contains(&key.as_str()) {
            if number(value) > 0.0 {
                out.insert(key.clone(), 1);
            }
        } else if PARTS.contains(&key.as_str()) {
            if !text.is_empty() {
                out.insert(key.clone(), 1);
            }
        } else if key == "ability_scroll" {
            for scroll in text.split_whitespace() {
                out.insert(scroll.to_string(), 1);
            }
        } else if matches!(text, "FLAWLESS" | "PERFECT") {
            out.insert(format!("gem {}", key), 1);
        }
    }
    for (name, level) in enchantments {
        if name.starts_with("ultimate") || (*level >= 7 && !CHEAP_ENCHANTS.contains(&name.as_str()))
        {
            out.insert(name.clone(), *level);
        }
    }
    out
}

/// Whether a sold item is clearly worth more than ours: it has a costly
/// upgrade ours lacks (or has lower) and ours has none that it lacks.
fn clearly_better(sold: &Upgrades, ours: &Upgrades) -> bool {
    let exceeds = |a: &Upgrades, b: &Upgrades| {
        a.iter()
            .any(|(name, level)| *level > b.get(name).copied().unwrap_or(0))
    };
    exceeds(sold, ours) && !exceeds(ours, sold)
}

/// Uuid and costly upgrades of the item at `slot` of the cached inventory
/// JSON. `None` when its SkyBlock data can't be read.
fn own_item(inventory_json: &str, slot: u64) -> Option<(Option<String>, Upgrades)> {
    use serde_json::Value;
    let inv: Value = serde_json::from_str(inventory_json).ok()?;
    let custom = inv
        .get("slots")?
        .as_array()?
        .get(slot as usize)?
        .get("nbt")?
        .get("minecraft:custom_data")?;
    let custom = custom.get("nbt").unwrap_or(custom);
    let data = custom
        .get("ExtraAttributes")
        .unwrap_or(custom)
        .as_object()?;
    data.get("id")?;
    // The same flat spelling as Coflnet's.
    let mut flat = serde_json::Map::new();
    let mut enchantments: Vec<(String, u32)> = Vec::new();
    for (key, value) in data {
        match (key.as_str(), value) {
            ("enchantments", Value::Object(e)) => {
                enchantments = e
                    .iter()
                    .filter_map(|(n, l)| Some((n.clone(), l.as_u64()? as u32)))
                    .collect();
            }
            ("gems", Value::Object(gems)) => {
                for (gem_slot, gem) in gems {
                    let quality = gem.get("quality").unwrap_or(gem);
                    flat.insert(gem_slot.clone(), quality.clone());
                }
            }
            ("petInfo", Value::String(info)) => {
                if let Ok(Value::Object(info)) = serde_json::from_str::<Value>(info) {
                    flat.extend(info);
                }
            }
            ("hot_potato_count", v) => {
                flat.insert("hpc".to_string(), v.clone());
            }
            (_, Value::Array(list)) => {
                let words: Vec<&str> = list.iter().filter_map(|v| v.as_str()).collect();
                flat.insert(key.clone(), Value::String(words.join(" ")));
            }
            (_, Value::Object(sub)) => {
                for (k, v) in sub {
                    flat.insert(format!("{}.{}", key, k), v.clone());
                }
            }
            (_, v) => {
                flat.insert(key.clone(), v.clone());
            }
        }
    }
    let uuid = data
        .get("uuid")
        .and_then(|u| u.as_str())
        .map(str::to_string);
    Some((uuid, costly_upgrades(&flat, &enchantments)))
}

/// The single-item BIN sales since `since` (unix time) in a sold-list
/// response. Rows that can't be read are left out.
fn parse_sales(json: &serde_json::Value, since: i64) -> Vec<Sale> {
    let Some(rows) = json.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            if row.get("bin")?.as_bool() != Some(true) || row.get("count")?.as_u64() != Some(1) {
                return None;
            }
            let end = row.get("end")?.as_str()?.trim_end_matches('Z');
            let end = chrono::NaiveDateTime::parse_from_str(end, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()?
                .and_utc()
                .timestamp();
            let price = row.get("highestBidAmount")?.as_u64()?;
            if price == 0 || end < since {
                return None;
            }
            let attributes = row
                .get("flattenedNbt")
                .and_then(|n| n.as_object())
                .cloned()
                .unwrap_or_default();
            let enchantments: Vec<(String, u32)> = row
                .get("enchantments")
                .and_then(|e| e.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|e| {
                            Some((
                                e.get("type")?.as_str()?.to_string(),
                                e.get("level")?.as_u64()? as u32,
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(Sale {
                price,
                end,
                rarity: row.get("tier")?.as_str()?.to_string(),
                variant: Variant::of(row.get("itemName")?.as_str()?),
                uuid: attributes
                    .get("uuid")
                    .and_then(|u| u.as_str())
                    .map(str::to_string),
                upgrades: costly_upgrades(&attributes, &enchantments),
            })
        })
        .collect()
}

/// Middle of `prices`, the upper one of an even number.
fn median(prices: &[u64]) -> Option<u64> {
    let mut sorted = prices.to_vec();
    sorted.sort_unstable();
    sorted.get(sorted.len() / 2).copied()
}

/// The lower of the medians of the newest 15 and the newest 5 `prices`
/// (newest first), and how many counted. `None` under [`SOLD_MIN_SALES`].
fn cautious_median(prices: &[u64]) -> Option<(u64, usize)> {
    if prices.len() < SOLD_MIN_SALES {
        return None;
    }
    let newest = |n: usize| &prices[..prices.len().min(n)];
    let m = median(newest(15))?.min(median(newest(5))?);
    Some((m, newest(15).len()))
}

/// What our item recently sold for ([`cautious_median`]) and the number of
/// sales behind it. A sale counts with the same rarity and [`Variant`]; sales
/// of this very item don't (`own_uuid`; without a uuid the newest sale at
/// `buy_price`). [`clearly_better`] items can only lower the result, never
/// raise it.
fn median_of_sales(
    sales: &[Sale],
    now: i64,
    rarity: &str,
    want: &Variant,
    own_uuid: Option<&str>,
    ours: &Upgrades,
    buy_price: Option<u64>,
) -> Option<(u64, usize)> {
    let mut same: Vec<&Sale> = sales
        .iter()
        .filter(|s| (now - SOLD_WINDOW_SECS..=now + 600).contains(&s.end))
        .filter(|s| s.rarity.eq_ignore_ascii_case(rarity) && s.variant == *want)
        .filter(|s| own_uuid.is_none() || s.uuid.as_deref() != own_uuid)
        .collect();
    same.sort_by_key(|s| std::cmp::Reverse(s.end));
    if own_uuid.is_none() {
        if let Some(i) = same.iter().position(|s| Some(s.price) == buy_price) {
            same.remove(i);
        }
    }
    let all: Vec<u64> = same.iter().map(|s| s.price).collect();
    let fair: Vec<u64> = same
        .iter()
        .filter(|s| !clearly_better(&s.upgrades, ours))
        .map(|s| s.price)
        .collect();
    let (all_median, _) = cautious_median(&all)?;
    let (fair_median, n) = cautious_median(&fair)?;
    Some((all_median.min(fair_median), n))
}

/// Goods of which every copy is the same.
fn is_identical_good(tag: &str) -> bool {
    tag.starts_with("DYE_")
}

/// The listing price given the `median` of recent sales: `live` (Coflnet's
/// price after the lowest-BIN rule), raised to 2% under the median when that is
/// 7% or more above `coflnet_price`, at most 20%. An `identical` good Coflnet prices over 1.1x
/// the median goes down to 2% under it, but not under the loss cap of
/// `buy_price` (see [`unprofitable_flip_price`]); without a buy price it
/// stays.
fn sold_median_price(
    coflnet_price: u64,
    live: u64,
    median: u64,
    identical: bool,
    buy_price: Option<u64>,
    lbin: Option<u64>,
) -> u64 {
    if coflnet_price >= SOLD_MAX_PRICE {
        return live;
    }
    let under = undercut_price(median, SOLD_UNDERCUT_PERCENT, 0);
    if identical && coflnet_price as u128 * 10 > median as u128 * 11 {
        // 1% under the lowest BIN is still the cheapest copy, so a rising market
        // isn't sold at its old median; at most 1.1x the median, one odd BIN
        // shouldn't set the price.
        let under = lbin.map_or(under, |l| {
            under.max(undercut_price(l, COMPARABLE_UNDERCUT_PERCENT, 0).min(median + median / 10))
        });
        return match buy_price {
            Some(buy) => unprofitable_flip_price(under, buy, lbin).min(coflnet_price),
            None => live,
        };
    }
    let cap = coflnet_price + coflnet_price * SOLD_MAX_RAISE_PERCENT / 100;
    // Under 100M: the relist script never cuts listings from there up.
    let wanted = under
        .min(undercut_price(cap, 0.0, 0))
        .min(SOLD_MAX_PRICE - 1_000);
    if (wanted as u128) * 100 < coflnet_price as u128 * (100 + SOLD_MIN_RAISE_PERCENT) as u128 {
        return live;
    }
    live.max(wanted)
}

/// The recent sales of `tag`, from the cache or with one request. `None` when
/// that fails or takes too long.
async fn recent_sales(tag: &str) -> Option<Arc<Vec<Sale>>> {
    let cached = SALES.lock().get(tag).cloned();
    if let Some((at, sales)) = cached {
        if at.elapsed() < SOLD_CACHE_TTL {
            return Some(sales);
        }
    }
    let client = client()?;
    if !pace_within(SOLD_MAX_QUEUE).await {
        return None;
    }
    // Coflnet ignores rarity and star filters here, so they are applied later.
    let url = format!("{}/auctions/tag/{}/sold?page=0&pageSize=500", API, tag);
    let response = client.get(&url).timeout(SOLD_TIMEOUT).send().await.ok()?;
    let body = response.error_for_status().ok()?.bytes().await.ok()?;
    let since = chrono::Utc::now().timestamp() - SOLD_WINDOW_SECS;
    // ~300 KB of JSON: not on a thread the buy path may need.
    let sales = tokio::task::spawn_blocking(move || {
        let json: serde_json::Value = serde_json::from_slice(&body).ok()?;
        json.is_array().then(|| parse_sales(&json, since))
    })
    .await
    .ok()??;
    let sales = Arc::new(sales);
    let mut cache = SALES.lock();
    cache.retain(|_, (at, _)| at.elapsed() < SOLD_CACHE_TTL);
    cache.insert(tag.to_string(), (Instant::now(), sales.clone()));
    Some(sales)
}

/// [`median_of_sales`] for the item at `slot` of the inventory JSON. `None`
/// (keep today's price) for expensive, mixed and master-starred items, too few
/// sales and any failure.
async fn sold_median(
    coflnet_price: u64,
    tag: &str,
    rarity: &str,
    item_name: &str,
    (inventory_json, slot): &(String, u64),
    buy_price: Option<u64>,
) -> Option<(u64, usize)> {
    let want = Variant::of(item_name);
    if coflnet_price >= SOLD_MAX_PRICE || want.master_stars > 0 || !tag_is_comparable(tag) {
        return None;
    }
    let (own_uuid, ours) = own_item(inventory_json, *slot)?;
    let Some(sales) = recent_sales(tag).await else {
        tracing::warn!(
            "[createAuction] {}: the recent sales of {} could not be read, price unchanged",
            item_name,
            tag
        );
        return None;
    };
    median_of_sales(
        &sales,
        chrono::Utc::now().timestamp(),
        rarity,
        &want,
        own_uuid.as_deref(),
        &ours,
        buy_price,
    )
}

/// The price to list `item_name` at: Coflnet's `price`, raised by
/// [`market_price`] when the cheapest comparable BIN is higher (`lbin_rule`),
/// then checked against recent sales ([`sold_median_price`]) when
/// `sold_check` has the inventory JSON and the item's slot. A failed lookup
/// changes nothing.
pub async fn raise_to_market(
    price: u64,
    tag: &str,
    rarity: &str,
    item_name: &str,
    ingame_name: &str,
    lbin_rule: bool,
    sold_check: Option<&(String, u64)>,
) -> u64 {
    // Several copies can have cost different amounts: the dearest one's price
    // keeps every copy inside the loss cap.
    let buy_price = crate::ah_ledger::highest_open_cost(item_name);
    let lbin_lookup = async {
        if lbin_rule {
            comparable_lbin(tag, item_name, rarity, ingame_name).await
        } else {
            None
        }
    };
    let sold_lookup = async {
        match sold_check {
            Some(item) => sold_median(price, tag, rarity, item_name, item, buy_price).await,
            None => None,
        }
    };
    let (lbin, sold) = tokio::join!(lbin_lookup, sold_lookup);
    let live = lbin.map_or(price, |l| market_price(price, l));
    if let Some((median, count)) = sold {
        let listed =
            sold_median_price(price, live, median, is_identical_good(tag), buy_price, lbin);
        if listed != live {
            tracing::info!(
                "[createAuction] {} listed at {} instead of {}: recent sales ({} {}) have a median of {} over {} sales (Coflnet {}, lowest comparable BIN {:?}, bought {:?})",
                item_name, listed, live, rarity, tag, median, count, price, lbin, buy_price
            );
            return listed;
        }
        tracing::info!(
            "[createAuction] {}: recent sales ({} {}) have a median of {} over {} sales, price stays at {}",
            item_name, rarity, tag, median, count, live
        );
    }
    if let Some(lbin) = lbin.filter(|_| live > price) {
        tracing::info!(
            "[createAuction] {} listed at {} instead of Coflnet's {}: cheapest comparable BIN ({} {}) is {}",
            item_name, live, price, rarity, tag, lbin
        );
    }
    live
}

/// `price`, held to the loss cap when it is under `buy_price`'s
/// [`max_loss_floor`]: see [`unprofitable_flip_price`]. `None` = no usable
/// buy price, keep `price`.
pub async fn loss_capped_price(
    price: u64,
    buy_price: Option<u64>,
    comparable: Option<&(String, String)>,
    item_name: &str,
    ingame_name: &str,
) -> u64 {
    let Some(buy_price) = buy_price.filter(|b| price < max_loss_floor(*b)) else {
        return price;
    };
    let lbin = match comparable {
        Some((tag, rarity)) => comparable_lbin(tag, item_name, rarity, ingame_name).await,
        None => None,
    };
    let capped = unprofitable_flip_price(price, buy_price, lbin);
    tracing::info!(
        "[createAuction] Loss cap: {} listed at {} instead of {} (bought {}, lowest comparable BIN {:?}{})",
        item_name,
        capped,
        price,
        buy_price,
        lbin,
        if capped == price { ", crashed: no floor" } else { "" }
    );
    capped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_comes_from_the_first_history_day() {
        let h = serde_json::json!([
            {"min": 1.0, "time": "2025-06-08T00:00:00"},
            {"min": 2.0, "time": "2025-06-17T00:00:00"}
        ]);
        assert_eq!(first_day(&h), Some(1_749_340_800));
        assert_eq!(first_day(&serde_json::json!([])), None);
    }

    #[test]
    fn own_listings_and_stacks_are_skipped() {
        let a = serde_json::json!([
            {"startingBid": 20_000_000, "count": 1, "bin": true, "auctioneerId": "abcd"},
            {"startingBid": 24_490_000, "count": 1, "bin": true, "auctioneerId": "ef01"},
            {"startingBid": 10_000_000, "count": 4, "bin": true, "auctioneerId": "ef02"},
            {"startingBid": 26_000_000, "count": 1, "bin": true, "auctioneerId": "ef03"}
        ]);
        assert_eq!(lowest_foreign_bin(&a, Some("abcd")), Some(24_490_000));
        assert_eq!(lowest_foreign_bin(&a, None), Some(20_000_000));
    }

    #[test]
    fn unprofitable_flips_list_at_most_five_percent_under_cost_unless_crashed() {
        // 10M buy: keep >= 9.5M after the 2% fee and 1% tax.
        let floor = max_loss_floor(10_000_000);
        let proceeds = floor - listing_fee(floor) - floor / 100;
        assert!(
            (9_490_000..=9_510_000).contains(&proceeds),
            "{floor} -> {proceeds}"
        );
        assert!(floor < break_even_price(10_000_000));
        // Coflnet says 8M: raised to the floor.
        assert_eq!(unprofitable_flip_price(8_000_000, 10_000_000, None), floor);
        assert_eq!(
            unprofitable_flip_price(8_000_000, 10_000_000, Some(9_000_000)),
            floor
        );
        // Coflnet above the floor: kept.
        assert_eq!(
            unprofitable_flip_price(11_000_000, 10_000_000, None),
            11_000_000
        );
        // Crashed (lowest BIN more than 20% under the buy): Coflnet's price.
        assert!(crashed(7_900_000, 10_000_000));
        assert!(!crashed(8_000_000, 10_000_000));
        assert_eq!(
            unprofitable_flip_price(7_500_000, 10_000_000, Some(7_900_000)),
            7_500_000
        );
        // Coflnet still values it higher: its price, not the lowest BIN's.
        assert_eq!(
            unprofitable_flip_price(8_500_000, 10_000_000, Some(7_900_000)),
            8_500_000
        );
    }

    #[test]
    fn price_is_undercut_tidied_and_floored() {
        assert_eq!(undercut_price(24_490_000, 5.0, 0), 23_265_000);
        assert_eq!(undercut_price(24_490_000, 5.0, 24_000_000), 24_000_000);
        assert_eq!(undercut_price(51_234, 5.0, 0), 48_670);
        let be = break_even_price(23_999_980);
        // 2% listing fee + 1% claim tax on a ~24.7M price
        assert!(be > 24_700_000 && be < 24_800_000, "{be}");
    }

    #[test]
    fn comparable_price_only_raises_and_is_capped() {
        // Market above Coflnet: 1% under the cheapest comparable BIN.
        assert_eq!(market_price(30_000_000, 31_000_000), 30_690_000);
        // Far above: capped at +10%.
        assert_eq!(market_price(30_000_000, 60_000_000), 33_000_000);
        // Market below Coflnet: Coflnet's price stays.
        assert_eq!(market_price(30_000_000, 20_000_000), 30_000_000);
        // Within 1%: never under Coflnet.
        assert_eq!(market_price(30_000_000, 30_100_000), 30_000_000);
    }

    #[test]
    fn rarity_comes_from_the_rarity_line() {
        let lore = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            rarity_from_lore(&lore(&[
                "§7Damage: §c+100",
                "",
                "§6§lLEGENDARY DUNGEON SWORD"
            ])),
            Some("LEGENDARY")
        );
        assert_eq!(
            rarity_from_lore(&lore(&["§d§l§ka§r §d§lMYTHIC CHESTPLATE §d§l§ka"])),
            Some("MYTHIC")
        );
        assert_eq!(rarity_from_lore(&lore(&["§9§lUNCOMMON"])), Some("UNCOMMON"));
        assert_eq!(
            rarity_from_lore(&lore(&["§c§lVERY SPECIAL"])),
            Some("VERY_SPECIAL")
        );
        assert_eq!(
            rarity_from_lore(&lore(&["§7Rare items drop here", "§8Nothing"])),
            None
        );
    }

    #[test]
    fn comparable_listings_match_stars_level_and_skin() {
        let a = serde_json::json!([
            {"startingBid": 20_000_000, "count": 1, "bin": true, "auctioneerId": "own", "tier": "MYTHIC", "itemName": "Heroic Hyperion ✪✪✪✪✪"},
            {"startingBid": 21_000_000, "count": 1, "bin": true, "auctioneerId": "b", "tier": "MYTHIC", "itemName": "Heroic Hyperion ✪✪✪✪"},
            {"startingBid": 22_000_000, "count": 1, "bin": true, "auctioneerId": "c", "tier": "LEGENDARY", "itemName": "Hyperion ✪✪✪✪✪"},
            {"startingBid": 23_000_000, "count": 1, "bin": true, "auctioneerId": "d", "tier": "MYTHIC", "itemName": "Hyperion ✪✪✪✪✪➊"},
            {"startingBid": 24_000_000, "count": 1, "bin": true, "auctioneerId": "e", "tier": "MYTHIC", "itemName": "Suspicious Hyperion ✪✪✪✪✪"}
        ]);
        let want = Variant::of("Withered Hyperion ✪✪✪✪✪");
        assert_eq!(
            lowest_comparable_bin(&a, Some("own"), "MYTHIC", &want),
            Some(24_000_000)
        );
        let pets = serde_json::json!([
            {"startingBid": 5_000_000, "count": 1, "bin": true, "auctioneerId": "b", "tier": "LEGENDARY", "itemName": "[Lvl 100] Baby Yeti ✦"},
            {"startingBid": 6_000_000, "count": 1, "bin": true, "auctioneerId": "c", "tier": "LEGENDARY", "itemName": "[Lvl 99] Baby Yeti"},
            {"startingBid": 7_000_000, "count": 1, "bin": true, "auctioneerId": "d", "tier": "LEGENDARY", "itemName": "[Lvl 100] Baby Yeti"}
        ]);
        let want = Variant::of("[Lvl 100] Baby Yeti");
        assert_eq!(want.pet_level, Some(100));
        assert_eq!(
            lowest_comparable_bin(&pets, None, "LEGENDARY", &want),
            Some(7_000_000)
        );
    }

    #[test]
    fn comparable_inputs_skip_stacks_and_mixed_tags() {
        let inv = serde_json::json!({"slots": [
            null,
            {"count": 1, "tag": "HYPERION", "lore": ["§7x", "§d§lMYTHIC DUNGEON SWORD"]},
            {"count": 3, "tag": "HYPERION", "lore": ["§d§lMYTHIC DUNGEON SWORD"]},
            {"count": 1, "tag": "ENCHANTED_BOOK", "lore": ["§9§lUNCOMMON"]},
            {"count": 1, "tag": "RUNE", "lore": ["§5§lEPIC"]},
            {"count": 1, "tag": "PET_BABY_YETI", "lore": ["§6§lLEGENDARY"]}
        ]})
        .to_string();
        assert_eq!(
            comparable_inputs(&inv, 1),
            Some(("HYPERION".to_string(), "MYTHIC".to_string()))
        );
        assert_eq!(comparable_inputs(&inv, 0), None);
        assert_eq!(comparable_inputs(&inv, 2), None);
        assert_eq!(comparable_inputs(&inv, 3), None);
        assert_eq!(comparable_inputs(&inv, 4), None);
        assert!(comparable_inputs(&inv, 5).is_some());
    }

    /// A sale of a recombobulated ✪✪✪✪✪ item, as Coflnet's sold list has it.
    fn sold(
        price: u64,
        end: &str,
        extra: &[(&str, &str)],
        ench: &[(&str, u32)],
    ) -> serde_json::Value {
        let mut nbt = serde_json::Map::new();
        nbt.insert("rarity_upgrades".to_string(), "1".into());
        for (k, v) in extra {
            nbt.insert(k.to_string(), (*v).into());
        }
        let ench: Vec<serde_json::Value> = ench
            .iter()
            .map(|(t, l)| serde_json::json!({"type": t, "level": l}))
            .collect();
        serde_json::json!({
            "itemName": "Ancient Necron's Leggings ✪✪✪✪✪", "highestBidAmount": price,
            "end": end, "bin": true, "count": 1, "tier": "MYTHIC",
            "enchantments": ench, "flattenedNbt": nbt
        })
    }

    fn unix(time: &str) -> i64 {
        chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S")
            .unwrap()
            .and_utc()
            .timestamp()
    }

    /// 15 recent sales of an item Coflnet prices at 34.3M, some with costly upgrades.
    fn necron_sales() -> serde_json::Value {
        const LS5: &[(&str, u32)] = &[("ultimate_last_stand", 5)];
        const GEMS: &[(&str, &str)] = &[
            ("COMBAT_0", "FLAWLESS"),
            ("JASPER_0", "PERFECT"),
            ("hpc", "15"),
        ];
        serde_json::Value::Array(vec![
            sold(
                50_000_000,
                "2025-06-20T19:29:45",
                &[],
                &[("ultimate_legion", 3)],
            ),
            sold(35_000_000, "2025-06-20T20:10:18", &[], &[]),
            sold(
                67_000_000,
                "2025-06-20T20:12:38",
                &[("hpc", "15")],
                &[("ultimate_legion", 5)],
            ),
            sold(48_888_888, "2025-06-20T20:28:03", &[], &[]),
            sold(48_000_000, "2025-06-20T21:29:09", &[], &[]),
            sold(
                128_888_777,
                "2025-06-20T22:19:00",
                GEMS,
                &[("ultimate_legion", 5)],
            ),
            sold(
                77_777_777,
                "2025-06-20T22:51:17",
                &[("dye_item", "DYE_PASTEL_SKY")],
                LS5,
            ),
            sold(25_000_000, "2025-06-20T22:55:15", &[], &[]),
            sold(48_000_000, "2025-06-20T23:08:58", &[("hpc", "15")], &[]),
            sold(22_000_000, "2025-06-20T23:25:28", &[], &[]),
            sold(44_000_000, "2025-06-20T23:45:09", &[("uuid", "other")], LS5),
            sold(25_000_000, "2025-06-20T23:48:14", &[], &[]),
            sold(32_350_000, "2025-06-21T00:28:14", &[], &[]),
            sold(
                50_000_000,
                "2025-06-21T01:03:38",
                &[],
                &[("ultimate_legion", 3)],
            ),
            sold(55_000_000, "2025-06-21T01:07:35", GEMS, &[]),
        ])
    }

    #[test]
    fn recent_sales_raise_an_underpriced_item() {
        let now = unix("2025-06-21T01:30:00");
        let sales = parse_sales(&necron_sales(), now - SOLD_WINDOW_SECS);
        assert_eq!(sales.len(), 15);
        let want = Variant::of("Ancient Necron's Leggings ✪✪✪✪✪");
        let ours: Upgrades = [("rarity_upgrades", 1), ("ultimate_last_stand", 5)]
            .map(|(k, v)| (k.to_string(), v))
            .into();
        let of = |rarity: &str, want: &Variant, uuid: &str, now: i64| {
            median_of_sales(&sales, now, rarity, want, Some(uuid), &ours, None)
        };
        // Last 5: 44.0 of [55, 50, 32.35, 25, 44]; last 15: 48.0. The dyed
        // copy with the same enchant is clearly better and doesn't count.
        let (m, n) = of("MYTHIC", &want, "mine", now).unwrap();
        assert_eq!((m, n), (44_000_000, 14));
        // 20% cap over Coflnet's 34.3M.
        assert_eq!(
            sold_median_price(34_300_000, 34_300_000, m, false, None, None),
            41_160_000
        );
        // An earlier sale of this very item doesn't count.
        assert_eq!(of("MYTHIC", &want, "other", now), Some((32_350_000, 13)));
        // Other rarity, other stars, or older than 72 h: no answer.
        assert_eq!(of("LEGENDARY", &want, "mine", now), None);
        assert_eq!(
            of(
                "MYTHIC",
                &Variant::of("Necron's Leggings ✪✪✪✪"),
                "mine",
                now
            ),
            None
        );
        assert_eq!(of("MYTHIC", &want, "mine", now + 4 * 86_400), None);
    }

    #[test]
    fn clearly_better_sales_never_raise_the_median() {
        let now = unix("2025-06-21T01:30:00");
        let want = Variant::of("Necron's Leggings ✪✪✪✪✪");
        let ours: Upgrades = [("rarity_upgrades".to_string(), 1)].into();
        // Ours is bare: legion, last stand, gems and full potatoes don't count.
        let sales = parse_sales(&necron_sales(), 0);
        let (m, _) =
            median_of_sales(&sales, now, "MYTHIC", &want, Some("mine"), &ours, None).unwrap();
        assert_eq!(m, 25_000_000);
        assert_eq!(
            sold_median_price(34_300_000, 34_300_000, m, false, None, None),
            34_300_000
        );
        // Dropping cheap but better copies must not raise it either.
        let rows = serde_json::Value::Array(vec![
            sold(40_000_000, "2025-06-20T20:00:00", &[], &[]),
            sold(41_000_000, "2025-06-20T20:01:00", &[], &[]),
            sold(42_000_000, "2025-06-20T20:02:00", &[], &[]),
            sold(43_000_000, "2025-06-20T20:03:00", &[], &[]),
            sold(20_000_000, "2025-06-20T20:04:00", &[("hpc", "15")], &[]),
            sold(20_000_000, "2025-06-20T20:05:00", &[("hpc", "15")], &[]),
            sold(20_000_000, "2025-06-20T20:06:00", &[("hpc", "15")], &[]),
        ]);
        let sales = parse_sales(&rows, 0);
        let got = median_of_sales(&sales, now, "MYTHIC", &want, Some("mine"), &ours, None);
        assert_eq!(got, Some((20_000_000, 4)));
        // Too few comparable sales left.
        let sales = parse_sales(&serde_json::json!(rows.as_array().unwrap()[1..]), 0);
        assert_eq!(
            median_of_sales(&sales, now, "MYTHIC", &want, Some("mine"), &ours, None),
            None
        );
    }

    #[test]
    fn better_means_an_upgrade_more_and_none_less() {
        let u = |v: &[(&str, u32)]| -> Upgrades {
            v.iter().map(|(k, l)| (k.to_string(), *l)).collect()
        };
        let ours = u(&[("ultimate_legion", 3), ("rarity_upgrades", 1)]);
        assert!(clearly_better(
            &u(&[("ultimate_legion", 5), ("rarity_upgrades", 1)]),
            &ours
        ));
        assert!(!clearly_better(&ours, &ours));
        assert!(!clearly_better(&u(&[("rarity_upgrades", 1)]), &ours));
        // Swapped upgrades: neither is clearly better.
        assert!(!clearly_better(
            &u(&[("ultimate_wisdom", 5), ("rarity_upgrades", 1)]),
            &ours
        ));
    }

    #[test]
    fn dyes_priced_over_the_market_go_down_to_the_loss_floor_at_most() {
        // A dye: Coflnet 29.4M, last sales 23.0M, bought at 20M.
        assert_eq!(
            sold_median_price(
                29_399_999,
                29_399_999,
                23_000_000,
                true,
                Some(20_000_000),
                None
            ),
            22_540_000
        );
        // Coflnet 37.6M, bought at 26M: the 5% loss floor holds ...
        let floor = max_loss_floor(26_000_000);
        assert!(floor > 25_000_000 && floor < 26_000_000, "{floor}");
        let price = |lbin| {
            sold_median_price(
                37_600_000,
                37_600_000,
                23_000_000,
                true,
                Some(26_000_000),
                lbin,
            )
        };
        assert_eq!(price(None), floor);
        assert_eq!(price(Some(22_900_000)), floor);
        // ... unless the lowest BIN is over 20% under the buy price.
        assert_eq!(price(Some(20_000_000)), 22_540_000);
        // Every other seller asks more than the median: 1% under them.
        let rising = |lbin| {
            sold_median_price(
                29_399_999,
                29_399_999,
                23_000_000,
                true,
                Some(20_000_000),
                Some(lbin),
            )
        };
        assert_eq!(rising(24_000_000), 23_760_000);
        assert_eq!(rising(40_000_000), 25_300_000);
        assert_eq!(rising(21_000_000), 22_540_000);
        // Buy price unknown: not lowered.
        assert_eq!(
            sold_median_price(37_600_000, 38_000_000, 23_000_000, true, None, None),
            38_000_000
        );
        // Within 1.1x the median, and gear above it: never lowered.
        assert_eq!(
            sold_median_price(
                25_000_000,
                25_000_000,
                23_000_000,
                true,
                Some(20_000_000),
                None
            ),
            25_000_000
        );
        assert_eq!(
            sold_median_price(
                37_600_000,
                37_600_000,
                23_000_000,
                false,
                Some(20_000_000),
                None
            ),
            37_600_000
        );
        assert!(is_identical_good("DYE_SNOWFLAKE") && !is_identical_good("REAPER_SCYTHE"));
    }

    #[test]
    fn the_sales_rule_keeps_the_higher_price_and_stops_at_100m() {
        // Reaper Scythe: Coflnet 26.1M, median 32.5M, capped at +20%.
        assert_eq!(
            sold_median_price(26_100_000, 26_100_000, 32_500_000, false, None, None),
            31_320_000
        );
        // Wolf Talisman: 7.6M against 9.0M: 2% under the median.
        assert_eq!(
            sold_median_price(7_600_000, 7_600_000, 9_000_000, false, None, None),
            8_820_000
        );
        // Less than 7% to gain: Coflnet's price stays.
        assert_eq!(
            sold_median_price(30_000_000, 30_000_000, 32_000_000, false, None, None),
            30_000_000
        );
        // Never raised to 100M or more.
        assert_eq!(
            sold_median_price(92_000_000, 92_000_000, 120_000_000, false, None, None),
            99_999_000
        );
        // The lowest-BIN rule already went higher.
        assert_eq!(
            sold_median_price(30_000_000, 33_000_000, 32_000_000, false, None, None),
            33_000_000
        );
        // The Hyperion with missing scrolls keeps its 948M.
        assert_eq!(
            sold_median_price(948_000_000, 948_000_000, 1_105_000_000, false, None, None),
            948_000_000
        );
        assert_eq!(
            sold_median_price(100_000_000, 100_000_000, 120_000_000, false, None, None),
            100_000_000
        );
    }

    #[test]
    fn stacks_bids_and_broken_sales_are_left_out() {
        let good = sold(30_000_000, "2025-06-21T01:07:35", &[], &[]);
        let with = |key: &str, value: serde_json::Value| {
            let mut row = good.clone();
            row[key] = value;
            row
        };
        let rows = serde_json::json!([
            good,
            with("count", 4.into()),
            with("bin", false.into()),
            with("highestBidAmount", 0.into()),
            with("end", "yesterday".into()),
            with("end", "2025-06-01T00:00:00".into()),
            with("tier", serde_json::Value::Null),
            7
        ]);
        assert_eq!(parse_sales(&rows, unix("2025-06-18T00:00:00")).len(), 1);
        assert!(parse_sales(&serde_json::json!({"error": "x"}), 0).is_empty());
    }

    #[test]
    fn own_purchase_without_uuid_is_dropped_once() {
        let mut row = sold(25_000_000, "2025-06-20T11:21:39", &[], &[]);
        row["itemName"] = "Snowflake Dye".into();
        let mut rows = vec![row.clone(), row.clone()];
        for (price, minute) in [(23_000_000u64, 1), (23_800_000, 2), (22_500_000, 3)] {
            row["highestBidAmount"] = price.into();
            row["end"] = format!("2025-06-20T11:0{}:00", minute).into();
            rows.push(row.clone());
        }
        let sales = parse_sales(&serde_json::Value::Array(rows), 0);
        let now = unix("2025-06-20T12:00:00");
        let want = Variant::of("Snowflake Dye");
        let none = Upgrades::new();
        let ours = &sales[0].upgrades;
        let get = |buy| median_of_sales(&sales, now, "MYTHIC", &want, None, ours, buy);
        assert_eq!(get(Some(25_000_000)).map(|(_, n)| n), Some(4));
        assert_eq!(get(None).map(|(_, n)| n), Some(5));
        assert!(!clearly_better(&none, ours));
    }

    #[test]
    fn own_upgrades_are_read_from_the_inventory() {
        let data = serde_json::json!({
            "id": "POWER_WITHER_LEGGINGS", "uuid": "00000000-0000-4000-8000-000000000003",
            "rarity_upgrades": 1, "hot_potato_count": 15, "upgrade_level": 5,
            "enchantments": {"growth": 5, "protection": 6, "ultimate_last_stand": 5, "ferocious_mana": 8},
            "gems": {
                "COMBAT_0": {"quality": "FLAWLESS", "uuid": "x"}, "COMBAT_0_gem": "JASPER",
                "JASPER_0": "FINE", "unlocked_slots": ["JASPER_0"]
            },
            "ability_scroll": ["IMPLOSION_SCROLL", "WITHER_SHIELD_SCROLL"],
            "hook": {"part": "hotspot_hook", "uuid": "y"}
        });
        let want: Vec<(String, u32)> = [
            ("IMPLOSION_SCROLL", 1),
            ("WITHER_SHIELD_SCROLL", 1),
            ("ferocious_mana", 8),
            ("gem COMBAT_0", 1),
            ("hook.part", 1),
            ("hpc", 1),
            ("rarity_upgrades", 1),
            ("ultimate_last_stand", 5),
        ]
        .map(|(k, v)| (k.to_string(), v))
        .into();
        // All three places the custom data can be in.
        for custom in [
            serde_json::json!({"nbt": {"ExtraAttributes": data}}),
            serde_json::json!({"nbt": data}),
            data.clone(),
        ] {
            let inv =
                serde_json::json!({"slots": [null, {"nbt": {"minecraft:custom_data": custom}}]})
                    .to_string();
            let (uuid, upgrades) = own_item(&inv, 1).unwrap();
            assert_eq!(
                uuid.as_deref(),
                Some("00000000-0000-4000-8000-000000000003")
            );
            assert_eq!(upgrades.into_iter().collect::<Vec<_>>(), want);
            assert_eq!(own_item(&inv, 0), None);
        }
        let pet = serde_json::json!({"slots": [{"nbt": {"minecraft:custom_data": {
            "id": "PET", "petInfo": "{\"type\":\"BABY_YETI\",\"heldItem\":\"PET_ITEM_TIER_BOOST\"}"
        }}}]});
        let (uuid, upgrades) = own_item(&pet.to_string(), 0).unwrap();
        assert_eq!(uuid, None);
        assert!(upgrades.contains_key("heldItem"));
    }

    #[test]
    fn pets_and_starred_items_keep_coflnet_price() {
        assert!(lbin_applies("Oxidized Pocket Lightning Rod"));
        assert!(!lbin_applies("[Lvl 100] Copper Golem"));
        assert!(!lbin_applies("Wolfhound Helmet ✪✪✪✪✪"));
    }
}

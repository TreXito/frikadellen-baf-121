//! Live bazaar market data for trading decisions: best bid/ask and weekly
//! volumes per product from Hypixel's public bazaar API, item names mapped to
//! product ids via Coflnet, and a 24 h price history for spike checks.
//!
//! Refreshed once a minute, and never inside the AH flip window (parsing the
//! 3.6 MB response costs CPU the buy path would otherwise get). Everything here
//! is read-only for callers: `quote_by_name` / `quote_by_tag` /
//! `median_mid_24h` / `median_spread_24h`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use once_cell::sync::Lazy;
use parking_lot::RwLock;
use tracing::{debug, info, warn};

use crate::bazaar_cleanup::norm;

/// One product's market state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MarketQuote {
    /// Highest buy order (what an instasell gets).
    pub best_bid: f64,
    /// Lowest sell offer (what an instabuy pays). 0 when nobody sells.
    pub best_ask: f64,
    /// Units instasold into buy orders over the last 7 days: our buy orders
    /// fill from this flow.
    pub sell_moving_week: f64,
    /// Units instabought from sell offers over the last 7 days: our sell
    /// offers fill from this flow.
    pub buy_moving_week: f64,
}

impl MarketQuote {
    /// Units per hour that fill buy orders.
    pub fn instasells_per_hour(&self) -> f64 {
        self.sell_moving_week / 168.0
    }
    /// Units per hour that fill sell offers.
    pub fn instabuys_per_hour(&self) -> f64 {
        self.buy_moving_week / 168.0
    }
    /// Coins per hour the slower side of the book turns over.
    pub fn turnover_per_hour(&self) -> f64 {
        self.instasells_per_hour().min(self.instabuys_per_hour()) * self.best_bid.max(0.0)
    }
    /// What a sell offer 0.1 under the lowest one brings over what a buy order
    /// 0.1 over the highest one pays, before tax (1.05 = 5% apart). None
    /// without bids or offers.
    pub fn spread_ratio(&self) -> Option<f64> {
        (self.best_bid > 0.0 && self.best_ask > 0.1)
            .then(|| (self.best_ask - 0.1) / (self.best_bid + 0.1))
    }
    /// Mid price, or the bid when nobody sells.
    pub fn mid(&self) -> f64 {
        if self.best_ask > 0.0 && self.best_bid > 0.0 {
            (self.best_ask + self.best_bid) / 2.0
        } else {
            self.best_bid.max(self.best_ask)
        }
    }
}

#[derive(Default)]
struct Market {
    by_tag: HashMap<String, MarketQuote>,
    /// norm(display name) -> product id.
    name_to_tag: HashMap<String, String>,
    fetched_at: Option<Instant>,
}

static MARKET: Lazy<RwLock<Market>> = Lazy::new(|| RwLock::new(Market::default()));

/// Mid-price and spread samples, one per product every `HISTORY_STEP_SECS`,
/// for the last 24 h. Persisted next to the executable so a rest-break restart
/// keeps it.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct History {
    /// product id -> [(unix secs, mid)]
    mids: HashMap<String, Vec<(u64, f64)>>,
    /// product id -> [(unix secs, [`MarketQuote::spread_ratio`])]
    #[serde(default)]
    spreads: HashMap<String, Vec<(u64, f64)>>,
}
static HISTORY: Lazy<RwLock<History>> = Lazy::new(|| RwLock::new(History::default()));
const HISTORY_STEP_SECS: u64 = 600;
const HISTORY_SPAN_SECS: u64 = 24 * 3600;

/// Quote for a product id (e.g. "ENCHANTED_TITANIUM"). None until the first
/// refresh or for unknown ids.
pub fn quote_by_tag(tag: &str) -> Option<MarketQuote> {
    MARKET.read().by_tag.get(tag).copied()
}

/// Product id for a bazaar display name ("§aEnchanted Titanium", " Fine Jasper
/// Gemstone" with its icon, ...). None when the name isn't a bazaar product.
pub fn tag_for_name(name: &str) -> Option<String> {
    let m = MARKET.read();
    resolve_tag(&norm(name), &m.name_to_tag, |t| m.by_tag.contains_key(t))
}

/// Product id for a [`norm`]alised display name: Coflnet's item list, then the
/// name as an id, then Coflnet's name for an enchanted book.
pub fn resolve_tag(
    key: &str,
    names: &HashMap<String, String>,
    is_product: impl Fn(&str) -> bool,
) -> Option<String> {
    if let Some(t) = names.get(key) {
        return Some(t.clone());
    }
    // Plain upper-snake fallback ("Enchanted Titanium" -> ENCHANTED_TITANIUM).
    let guess = key
        .to_uppercase()
        .replace([' ', '-'], "_")
        .replace('\'', "");
    if is_product(&guess) {
        return Some(guess);
    }
    // Books only through Coflnet's list, never an id built from the name:
    // "Looting VII" is ENCHANTMENT_LOOTING_NEW_7 while ENCHANTMENT_LOOTING_7
    // exists too, and "Duplex I" is ENCHANTMENT_ULTIMATE_REITERATE_1.
    let (list_name, level) = book_list_name(key)?;
    let tag = names.get(&list_name)?;
    (tag.starts_with("ENCHANTMENT_") && tag.ends_with(&format!("_{level}")) && is_product(tag))
        .then(|| tag.clone())
}

/// Coflnet's list name and the level of an enchanted book the bazaar shows
/// with a roman numeral: "legion i" -> ("legion 1 enchant", 1).
pub fn book_list_name(key: &str) -> Option<(String, usize)> {
    const ROMAN: [&str; 10] = ["i", "ii", "iii", "iv", "v", "vi", "vii", "viii", "ix", "x"];
    let (base, roman) = key.rsplit_once(' ')?;
    let level = ROMAN.iter().position(|r| *r == roman)? + 1;
    Some((format!("{base} {level} enchant"), level))
}

/// Quote for a bazaar display name.
pub fn quote_by_name(name: &str) -> Option<MarketQuote> {
    tag_for_name(name).and_then(|t| quote_by_tag(&t))
}

/// Age of the market data, None before the first refresh.
pub fn age() -> Option<Duration> {
    MARKET.read().fetched_at.map(|t| t.elapsed())
}

/// Median mid price of the last 24 h (None with fewer than 6 samples, i.e.
/// under an hour of history).
pub fn median_mid_24h(tag: &str) -> Option<f64> {
    median_of_samples(HISTORY.read().mids.get(tag)?)
}

/// Median [`MarketQuote::spread_ratio`] of the last 24 h, None like
/// [`median_mid_24h`].
pub fn median_spread_24h(tag: &str) -> Option<f64> {
    median_of_samples(HISTORY.read().spreads.get(tag)?)
}

fn median_of_samples(v: &[(u64, f64)]) -> Option<f64> {
    if v.len() < 6 {
        return None;
    }
    let mut xs: Vec<f64> = v.iter().map(|(_, m)| *m).filter(|m| *m > 0.0).collect();
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some(xs[xs.len() / 2])
}

/// Every product's quote and when they were fetched (for the own-pick
/// selector, once per refresh).
pub fn all_quotes() -> Option<(Instant, HashMap<String, MarketQuote>)> {
    let m = MARKET.read();
    m.fetched_at.map(|t| (t, m.by_tag.clone()))
}

/// When the quotes were last refreshed.
pub fn fetched_at() -> Option<Instant> {
    MARKET.read().fetched_at
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn history_path() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("bazaar_price_history.json")))
        .unwrap_or_else(|| std::path::PathBuf::from("bazaar_price_history.json"))
}

/// Parse Hypixel's /v2/skyblock/bazaar response.
pub fn parse_bazaar(v: &serde_json::Value) -> HashMap<String, MarketQuote> {
    let mut out = HashMap::new();
    let Some(products) = v.get("products").and_then(|p| p.as_object()) else {
        return out;
    };
    for (tag, p) in products {
        let price = |key: &str| {
            p.get(key)
                .and_then(|s| s.as_array())
                .and_then(|a| a.first())
                .and_then(|o| o.get("pricePerUnit"))
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0)
        };
        let qs = p.get("quick_status");
        let week = |key: &str| {
            qs.and_then(|q| q.get(key))
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0)
        };
        out.insert(
            tag.clone(),
            MarketQuote {
                // sell_summary = buy orders (bids), buy_summary = sell offers (asks).
                best_bid: price("sell_summary"),
                best_ask: price("buy_summary"),
                sell_moving_week: week("sellMovingWeek"),
                buy_moving_week: week("buyMovingWeek"),
            },
        );
    }
    out
}

async fn fetch_market(client: &reqwest::Client) -> Option<HashMap<String, MarketQuote>> {
    let v: serde_json::Value = client
        .get("https://api.hypixel.net/v2/skyblock/bazaar")
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let m = parse_bazaar(&v);
    (!m.is_empty()).then_some(m)
}

async fn fetch_names(client: &reqwest::Client) -> Option<HashMap<String, String>> {
    let v: serde_json::Value = client
        .get("https://sky.coflnet.com/api/items")
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let mut out: HashMap<String, String> = HashMap::new();
    // A name two items share says nothing about which one is meant.
    let mut ambiguous: HashSet<String> = HashSet::new();
    for it in v.as_array()? {
        let bazaar = it
            .get("flags")
            .and_then(|f| f.as_str())
            .is_some_and(|f| f.contains("BAZAAR"));
        if !bazaar {
            continue;
        }
        if let (Some(name), Some(tag)) = (
            it.get("name").and_then(|x| x.as_str()),
            it.get("tag").and_then(|x| x.as_str()),
        ) {
            let key = norm(name);
            if out
                .insert(key.clone(), tag.to_string())
                .is_some_and(|old| old != tag)
            {
                ambiguous.insert(key);
            }
        }
    }
    out.retain(|k, _| !ambiguous.contains(k));
    (!out.is_empty()).then_some(out)
}

fn record_history(quotes: &HashMap<String, MarketQuote>) {
    let mut h = HISTORY.write();
    // The file is several MB: only written when a sample was added.
    if !add_samples(&mut h, quotes, now_secs()) {
        return;
    }
    let json = serde_json::to_string(&*h);
    // The buy gate reads the history: don't hold the lock while writing.
    drop(h);
    if let Ok(s) = json {
        let _ = crate::utils::write_atomic(&history_path(), s.as_bytes(), false);
    }
}

/// Add the samples that are due and drop those over 24 h old. True when one
/// was added.
fn add_samples(h: &mut History, quotes: &HashMap<String, MarketQuote>, now: u64) -> bool {
    let mut added = false;
    let mut push = |v: &mut Vec<(u64, f64)>, x: f64| {
        if v.last()
            .is_some_and(|(t, _)| now.saturating_sub(*t) < HISTORY_STEP_SECS)
        {
            return;
        }
        v.push((now, x));
        v.retain(|(t, _)| now.saturating_sub(*t) <= HISTORY_SPAN_SECS);
        added = true;
    };
    for (tag, q) in quotes {
        // Only products that trade: keeps the file small.
        if q.turnover_per_hour() < 1_000_000.0 {
            continue;
        }
        push(h.mids.entry(tag.clone()).or_default(), q.mid());
        if let Some(r) = q.spread_ratio() {
            push(
                h.spreads.entry(tag.clone()).or_default(),
                (r * 1e5).round() / 1e5,
            );
        }
    }
    let live = |v: &Vec<(u64, f64)>| {
        v.last()
            .is_some_and(|(t, _)| now.saturating_sub(*t) <= HISTORY_SPAN_SECS)
    };
    h.mids.retain(|_, v| live(v));
    h.spreads.retain(|_, v| live(v));
    added
}

static STARTED: AtomicBool = AtomicBool::new(false);

/// Start the refresh loop (once per process). `in_ah_window` returns true
/// while AH flips are incoming; refreshes wait until it is false.
pub fn spawn_refresher(in_ah_window: impl Fn() -> bool + Send + Sync + 'static) {
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    if let Ok(s) = std::fs::read_to_string(history_path()) {
        if let Ok(h) = serde_json::from_str::<History>(&s) {
            *HISTORY.write() = h;
        }
    }
    tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .user_agent("frikadellen-baf")
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_default();
        let mut names_at: Option<Instant> = None;
        loop {
            // Never parse during the AH burst.
            let mut waited = 0;
            while in_ah_window() && waited < 40 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                waited += 1;
            }
            if names_at.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
                if let Some(n) = fetch_names(&client).await {
                    debug!("[BzMarket] {} bazaar item names", n.len());
                    MARKET.write().name_to_tag = n;
                    names_at = Some(Instant::now());
                }
            }
            match fetch_market(&client).await {
                Some(q) => {
                    record_history(&q);
                    let first = MARKET.read().fetched_at.is_none();
                    let mut m = MARKET.write();
                    m.by_tag = q;
                    m.fetched_at = Some(Instant::now());
                    if first {
                        info!(
                            "[BzMarket] Bazaar market data loaded ({} products)",
                            m.by_tag.len()
                        );
                    }
                }
                None => warn!("[BzMarket] Bazaar API refresh failed"),
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

/// Test hook: install market data directly.
#[doc(hidden)]
pub fn set_for_test(by_tag: HashMap<String, MarketQuote>, names: HashMap<String, String>) {
    let mut m = MARKET.write();
    m.by_tag = by_tag;
    m.name_to_tag = names;
    m.fetched_at = Some(Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bids_asks_and_volumes() {
        let v = serde_json::json!({"products":{"ENCHANTED_TITANIUM":{
            "sell_summary":[{"pricePerUnit":17000.0,"amount":10}],
            "buy_summary":[{"pricePerUnit":17600.0,"amount":5}],
            "quick_status":{"sellMovingWeek":168000.0,"buyMovingWeek":336000.0}}}});
        let m = parse_bazaar(&v);
        let q = m["ENCHANTED_TITANIUM"];
        assert_eq!(q.best_bid, 17000.0);
        assert_eq!(q.best_ask, 17600.0);
        assert_eq!(q.instasells_per_hour(), 1000.0);
        assert_eq!(q.turnover_per_hour(), 1000.0 * 17000.0);
    }

    #[test]
    fn history_keeps_spreads_next_to_mids() {
        // A file written before the spreads existed still loads.
        let mut h: History = serde_json::from_str(r#"{"mids":{"A":[[1000,5.0]]}}"#).unwrap();
        assert!(h.spreads.is_empty());
        let q = MarketQuote {
            best_bid: 99_999.9,
            best_ask: 110_000.1,
            sell_moving_week: 1e6,
            buy_moving_week: 1e6,
        };
        let quotes: HashMap<String, MarketQuote> = [("A".to_string(), q)].into_iter().collect();
        assert!(add_samples(&mut h, &quotes, 1_100), "first spread sample");
        assert_eq!((h.mids["A"].len(), h.spreads["A"].len()), (1, 1));
        assert!(
            !add_samples(&mut h, &quotes, 1_160),
            "nothing due, nothing written"
        );
        for i in 1..=5 {
            assert!(add_samples(&mut h, &quotes, 1_100 + i * HISTORY_STEP_SECS));
        }
        assert_eq!(median_of_samples(&h.spreads["A"]), Some(1.1));
        assert_eq!(
            median_of_samples(&h.spreads["A"][..5]),
            None,
            "under an hour"
        );
        // A day later only the new sample is left.
        assert!(add_samples(&mut h, &quotes, 200_000));
        assert_eq!(h.spreads["A"].len(), 1);
        assert_eq!(
            MarketQuote {
                best_bid: 5.0,
                ..Default::default()
            }
            .spread_ratio(),
            None
        );
    }

    #[test]
    fn books_resolve_only_through_coflnets_list() {
        // Names and ids from Coflnet's item list and Hypixel's product list.
        let names: HashMap<String, String> = [
            ("legion 1 enchant", "ENCHANTMENT_ULTIMATE_LEGION_1"),
            ("duplex 1 enchant", "ENCHANTMENT_ULTIMATE_REITERATE_1"),
            ("looting 7 enchant", "ENCHANTMENT_LOOTING_NEW_7"),
            ("vampiric vitality 5 enchant", "ENCHANTMENT_MANA_VAMPIRE_5"),
            ("wrong level 2 enchant", "ENCHANTMENT_WRONG_LEVEL_3"),
            ("not traded 1 enchant", "ENCHANTMENT_NOT_TRADED_1"),
            ("fine jasper gemstone", "FINE_JASPER_GEM"),
        ]
        .iter()
        .map(|(n, t)| (n.to_string(), t.to_string()))
        .collect();
        let product = |t: &str| {
            [
                "ENCHANTMENT_LOOTING_7",
                "ENCHANTMENT_GROWTH_1",
                "ENCHANTED_TITANIUM",
            ]
            .contains(&t)
                || (t != "ENCHANTMENT_NOT_TRADED_1" && names.values().any(|v| v == t))
        };
        let tag = |n: &str| resolve_tag(&norm(n), &names, product);
        assert_eq!(
            tag("Legion I").as_deref(),
            Some("ENCHANTMENT_ULTIMATE_LEGION_1")
        );
        assert_eq!(
            tag("§d§lDuplex I").as_deref(),
            Some("ENCHANTMENT_ULTIMATE_REITERATE_1")
        );
        assert_eq!(
            tag("Looting VII").as_deref(),
            Some("ENCHANTMENT_LOOTING_NEW_7")
        );
        assert_eq!(
            tag("Vampiric Vitality V").as_deref(),
            Some("ENCHANTMENT_MANA_VAMPIRE_5")
        );
        // Another level, a book not in the list, a level that does not match
        // and an id that is not traded: no tag rather than a wrong one.
        assert_eq!(tag("Legion II"), None);
        assert_eq!(tag("Growth I"), None);
        assert_eq!(tag("Wrong Level II"), None);
        assert_eq!(tag("Not Traded I"), None);
        // Ordinary items as before.
        assert_eq!(
            tag("Fine Jasper Gemstone").as_deref(),
            Some("FINE_JASPER_GEM")
        );
        assert_eq!(
            tag("Enchanted Titanium").as_deref(),
            Some("ENCHANTED_TITANIUM")
        );
        assert_eq!(tag("Unknown Thing"), None);
    }
}

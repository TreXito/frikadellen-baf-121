//! Bazaar BUY decision: should a Coflnet buy recommendation be placed, at
//! what price and size? Pure function over market data so it is testable.
//!
//! Losses come mostly from items bought while unsold units are still held and
//! from thin margins, so: one lot per item, net margin 2-40% after tax,
//! turnover >= 20M/h, no buying >10% above the 24 h median. Small orders earn
//! little for a whole buy/claim/sell/claim cycle, so an order is sized to 5% of
//! the item's hourly volume (at most `bazaar_buy_max_order_value`).

use crate::bazaar_market::MarketQuote;

/// Tunables (config keys `bazaar_buy_*`).
#[derive(Clone, Debug)]
pub struct BuyGateConfig {
    pub tax_percent: f64,
    pub min_margin_percent: f64,
    pub max_margin_percent: f64,
    pub min_turnover_per_hour: f64,
    pub max_spike_percent: f64,
    /// Order size as a share of the item's hourly instasell volume (0.05).
    pub volume_share: f64,
    pub max_order_value: f64,
    pub min_order_value: f64,
    /// Smallest expected profit of one order, see [`expected_profit`]
    /// (`bazaar_min_order_profit`). 0 = off.
    pub min_order_profit: f64,
    /// Lower-case item names or upper-case product ids never bought.
    pub skip_items: Vec<String>,
}

impl Default for BuyGateConfig {
    fn default() -> Self {
        Self {
            tax_percent: 1.125,
            min_margin_percent: 2.0,
            max_margin_percent: 40.0,
            min_turnover_per_hour: 20_000_000.0,
            max_spike_percent: 10.0,
            volume_share: 0.05,
            max_order_value: 15_000_000.0,
            min_order_value: 250_000.0,
            min_order_profit: 250_000.0,
            skip_items: default_skip_items(),
        }
    }
}

/// Items that earn little per order slot (2-4% net), too volatile, or without a
/// sell recommendation.
pub fn default_skip_items() -> Vec<String> {
    [
        "REFINED_TUNGSTEN",
        "REFINED_UMBER",
        "REFINED_DIAMOND",
        "REFINED_MITHRIL",
        "TUNGSTEN_KEY",
        "UMBER_KEY",
        "SUMMONING_EYE",
        "BOOSTER_COOKIE",
        "RECOMBOBULATOR_3000",
        "WET_SPONGE",
        "ENCHANTMENT_ULTIMATE_WISE_5",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

static NO_EXIT: once_cell::sync::Lazy<
    parking_lot::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = once_cell::sync::Lazy::new(Default::default);
const NO_EXIT_BLOCK: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

fn no_exit_key(name: &str) -> String {
    crate::bazaar_cleanup::norm(name).to_lowercase()
}

/// Block BUYs of an item for 24 h: a lot of it got no Coflnet sell
/// recommendation and had to be listed by the bot itself (Packmaster Shard:
/// 17 buys over 4 days, never one sell recommendation).
pub fn block_no_exit(name: &str) {
    NO_EXIT
        .lock()
        .insert(no_exit_key(name), std::time::Instant::now());
}

pub fn is_no_exit(name: &str) -> bool {
    let mut m = NO_EXIT.lock();
    m.retain(|_, t| t.elapsed() < NO_EXIT_BLOCK);
    m.contains_key(&no_exit_key(name))
}

/// What the bot already has in this item.
#[derive(Clone, Copy, Debug, Default)]
pub struct Exposure {
    /// An open BUY order for the same item.
    pub open_buy: bool,
    /// Units bought and not yet sold (inventory or on offer), with or
    /// without a known cost.
    pub held_units: u64,
    /// Average cost of those units, if known.
    pub avg_cost: Option<f64>,
    /// Blocked because an earlier lot got no sell recommendation.
    pub no_exit: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum BuyDecision {
    Skip(String),
    Buy { price_per_unit: f64, amount: u64 },
}

fn is_skipped(name: &str, tag: Option<&str>, cfg: &BuyGateConfig) -> Option<String> {
    let lname = crate::bazaar_cleanup::norm(name).to_lowercase();
    let utag = tag.map(|t| t.to_uppercase());
    for s in &cfg.skip_items {
        if utag.as_deref() == Some(s.as_str()) || lname == s.to_lowercase() {
            return Some(format!("{} is on the skip list", name.trim()));
        }
    }
    if utag.as_deref().is_some_and(|t| t.starts_with("ESSENCE_"))
        || lname.starts_with("essence")
        || lname.ends_with(" essence")
    {
        return Some("essences are skipped".into());
    }
    if is_attribute_shard(name, tag) {
        return Some("attribute shards are skipped".into());
    }
    None
}

/// Bazaar products whose name ends in "Shard" but that are ordinary items,
/// not attribute shards (ids from Hypixel's product list).
const PLAIN_SHARDS: [&str; 5] = [
    "glacite shard",
    "prismarine shard",
    "enchanted prismarine shard",
    "meteor shard",
    "spooky shard",
];

/// Attribute shards (Packmaster etc.: no sell recommendations) are skipped.
/// Their product ids all start with `SHARD_`; the
/// dragon shards among them (`SHARD_POWER_DRAGON`, `SHARD_APEX_DRAGON`,
/// `SHARD_KOMODO_DRAGON`) stay buyable, and so do plain items such as
/// `GLACITE_SHARD`. With an id the id decides; the name is only the fallback
/// when the id is unknown.
pub fn is_attribute_shard(name: &str, tag: Option<&str>) -> bool {
    if let Some(t) = tag.map(str::to_uppercase) {
        return t.starts_with("SHARD_") && !t.ends_with("_DRAGON");
    }
    let lname = crate::bazaar_cleanup::norm(name).to_lowercase();
    lname.ends_with(" shard")
        && !lname.ends_with(" dragon shard")
        && !PLAIN_SHARDS.contains(&lname.as_str())
}

/// Highest top bid, as a multiple of Coflnet's price, that is still joined.
/// Recommendations are at most a minute old.
const MAX_BID_OVER_RECOMMENDATION: f64 = 1.3;

/// Net margin after tax (0.05 = 5%) at a spread, see
/// [`MarketQuote::spread_ratio`].
pub fn net_margin(spread_ratio: f64, tax_percent: f64) -> f64 {
    spread_ratio * (1.0 - tax_percent / 100.0) - 1.0
}

/// What an order is expected to earn after tax: its value times the lower of
/// the margin now and the 24 h median margin, so a spread that is only wide
/// this minute doesn't count. Orders with a low such value earn clearly less
/// per slot-hour than the rest. Without a median yet the margin now
/// decides alone: the real figure can only be lower.
pub fn expected_profit(price: f64, amount: u64, net_now: f64, net_median: Option<f64>) -> f64 {
    price * amount as f64 * net_median.map_or(net_now, |m| m.min(net_now))
}

/// Decide a buy. `coflnet_price`/`coflnet_amount` are the recommendation;
/// `market` the live quote (None = no data yet: only the static rules apply
/// and Coflnet's price/amount are kept); `median_24h` the item's 24 h median
/// mid, `median_spread_24h` its median [`MarketQuote::spread_ratio`];
/// `max_units` the stack/slot cap for this item.
#[allow(clippy::too_many_arguments)]
pub fn decide_buy(
    name: &str,
    tag: Option<&str>,
    coflnet_price: f64,
    coflnet_amount: u64,
    market: Option<MarketQuote>,
    median_24h: Option<f64>,
    median_spread_24h: Option<f64>,
    exposure: Exposure,
    max_units: u64,
    cfg: &BuyGateConfig,
) -> BuyDecision {
    if let Some(why) = is_skipped(name, tag, cfg) {
        return BuyDecision::Skip(why);
    }
    if exposure.no_exit {
        return BuyDecision::Skip(
            "an earlier lot got no sell recommendation (blocked 24 h)".into(),
        );
    }
    if exposure.open_buy {
        return BuyDecision::Skip("a buy order for it is already open".into());
    }
    if exposure.held_units > 0 {
        // Averaging down into a falling market lost money; a fresh buy at
        // about the same price is fine.
        let ok = exposure.avg_cost.is_some_and(|c| coflnet_price >= c * 0.98);
        if !ok {
            return BuyDecision::Skip(format!(
                "{} unsold unit(s) still held{}",
                exposure.held_units,
                exposure
                    .avg_cost
                    .map(|c| format!(" (cost {:.1} vs new {:.1})", c, coflnet_price))
                    .unwrap_or_default()
            ));
        }
    }

    // The value cap holds for a single unit too: such orders tie up the most
    // coins for the least profit.
    let over_cap = |price: f64| {
        (price > cfg.max_order_value).then(|| {
            BuyDecision::Skip(format!(
                "one unit costs {:.1}M, over the {:.0}M order cap",
                price / 1e6,
                cfg.max_order_value / 1e6
            ))
        })
    };
    if let Some(skip) = over_cap(coflnet_price) {
        return skip;
    }
    let Some(q) = market else {
        let by_value = (cfg.max_order_value / coflnet_price.max(0.1)).floor() as u64;
        return BuyDecision::Buy {
            price_per_unit: coflnet_price,
            amount: coflnet_amount.min(max_units.max(1)).min(by_value.max(1)),
        };
    };
    if q.best_bid <= 0.0 || q.best_ask <= 0.0 {
        return BuyDecision::Skip("no bids or no offers on the book".into());
    }
    // A top bid far over the recommendation is not this item's book (a wrong
    // product id) or a manipulated one: never follow it up.
    if q.best_bid > coflnet_price * MAX_BID_OVER_RECOMMENDATION {
        return BuyDecision::Skip(format!(
            "top bid {:.1} does not fit the recommendation at {:.1}",
            q.best_bid, coflnet_price
        ));
    }
    // Someone already bid above Coflnet's price: join the top instead of
    // queueing behind (the margin check below still applies).
    let price = if q.best_bid > coflnet_price + 0.05 {
        q.best_bid + 0.1
    } else {
        coflnet_price
    };
    if let Some(skip) = over_cap(price) {
        return skip;
    }
    let net = (q.best_ask - 0.1) * (1.0 - cfg.tax_percent / 100.0) / price - 1.0;
    if net * 100.0 < cfg.min_margin_percent {
        return BuyDecision::Skip(format!(
            "net margin {:.2}% < {:.1}%",
            net * 100.0,
            cfg.min_margin_percent
        ));
    }
    if net * 100.0 > cfg.max_margin_percent {
        return BuyDecision::Skip(format!("net margin {:.0}% looks manipulated", net * 100.0));
    }
    if q.turnover_per_hour() < cfg.min_turnover_per_hour {
        return BuyDecision::Skip(format!(
            "turnover {:.1}M/h < {:.0}M/h",
            q.turnover_per_hour() / 1e6,
            cfg.min_turnover_per_hour / 1e6
        ));
    }
    if let Some(med) = median_24h {
        if med > 0.0 && q.mid() > med * (1.0 + cfg.max_spike_percent / 100.0) {
            return BuyDecision::Skip(format!(
                "price {:.0}% above its 24 h median",
                (q.mid() / med - 1.0) * 100.0
            ));
        }
    }
    // Size: a share of the hourly instasell volume, at least Coflnet's
    // amount, capped by value and by stacks/slots.
    let by_volume = (q.instasells_per_hour() * cfg.volume_share).floor() as u64;
    let by_value = (cfg.max_order_value / price).floor() as u64;
    let amount = by_volume
        .max(coflnet_amount)
        .min(by_value)
        .min(max_units.max(1))
        .max(1);
    if price * amount as f64 + 1e-6 < cfg.min_order_value {
        return BuyDecision::Skip(format!(
            "order worth {:.0}k < {:.0}k",
            price * amount as f64 / 1e3,
            cfg.min_order_value / 1e3
        ));
    }
    let net_median = median_spread_24h.map(|r| net_margin(r, cfg.tax_percent));
    let profit = expected_profit(price, amount, net, net_median);
    if profit < cfg.min_order_profit {
        return BuyDecision::Skip(format!(
            "expected profit {:.0}k < {:.0}k (x{} @ {:.1}, net margin {:.1}% now, {} in 24 h)",
            profit / 1e3,
            cfg.min_order_profit / 1e3,
            amount,
            price,
            net * 100.0,
            net_median.map_or("unknown".to_string(), |m| format!("{:.1}%", m * 100.0))
        ));
    }
    BuyDecision::Buy {
        price_per_unit: (price * 10.0).round() / 10.0,
        amount,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(bid: f64, ask: f64, week_units: f64) -> MarketQuote {
        MarketQuote {
            best_bid: bid,
            best_ask: ask,
            sell_moving_week: week_units,
            buy_moving_week: week_units,
        }
    }
    fn cfg() -> BuyGateConfig {
        // The profit minimum has its own test.
        BuyGateConfig {
            min_order_profit: 0.0,
            ..BuyGateConfig::default()
        }
    }

    #[test]
    fn upsizes_to_five_percent_of_hourly_volume_capped_at_15m() {
        // 168k units/week = 1000/h; 5% = 50 units; 50 x 100k = 5M < 15M.
        let d = decide_buy(
            "Glacite Jewel",
            Some("GLACITE_JEWEL"),
            100_000.0,
            10,
            Some(q(99_999.9, 110_000.0, 168_000.0)),
            None,
            None,
            Exposure::default(),
            128,
            &cfg(),
        );
        assert_eq!(
            d,
            BuyDecision::Buy {
                price_per_unit: 100_000.0,
                amount: 50
            }
        );
        // Expensive item: value cap 15M / 1M = 15 units.
        let d = decide_buy(
            "Precursor Gear",
            None,
            1_000_000.0,
            1,
            Some(q(999_999.9, 1_100_000.0, 168_000.0)),
            None,
            None,
            Exposure::default(),
            128,
            &cfg(),
        );
        assert_eq!(
            d,
            BuyDecision::Buy {
                price_per_unit: 1_000_000.0,
                amount: 15
            }
        );
    }

    #[test]
    fn thin_margin_and_low_turnover_and_spikes_are_skipped() {
        // ask 101k: net = 100.9k*0.98875/100k - 1 = -0.2%.
        assert!(matches!(
            decide_buy(
                "X",
                None,
                100_000.0,
                10,
                Some(q(99_000.0, 101_000.0, 168_000.0)),
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Skip(_)
        ));
        // 168 units/week = 1/h * 100k = 0.1M/h turnover.
        assert!(matches!(
            decide_buy(
                "X",
                None,
                100_000.0,
                10,
                Some(q(99_000.0, 110_000.0, 168.0)),
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Skip(_)
        ));
        // mid 104.5k vs median 90k = +16%.
        assert!(matches!(
            decide_buy(
                "X",
                None,
                100_000.0,
                10,
                Some(q(99_000.0, 110_000.0, 168_000.0)),
                Some(90_000.0),
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Skip(_)
        ));
    }

    #[test]
    fn orders_under_the_profit_minimum_are_skipped() {
        assert_eq!(BuyGateConfig::default().min_order_profit, 250_000.0);
        let cfg = BuyGateConfig {
            min_order_profit: 500_000.0,
            ..BuyGateConfig::default()
        };
        let buy = |units_per_week: f64, ask: f64, spread: Option<f64>, cfg: &BuyGateConfig| {
            decide_buy(
                "X",
                None,
                100_000.0,
                10,
                Some(q(99_999.9, ask, units_per_week)),
                None,
                spread,
                Exposure::default(),
                128,
                cfg,
            )
        };
        let skipped =
            |d: BuyDecision| matches!(d, BuyDecision::Skip(why) if why.contains("expected profit"));
        // 50 units = 5M at 8.8% net: 438k. Twice the volume: 100 units, 875k.
        assert!(skipped(buy(168_000.0, 110_000.0, None, &cfg)));
        assert_eq!(
            buy(336_000.0, 110_000.0, None, &cfg),
            BuyDecision::Buy {
                price_per_unit: 100_000.0,
                amount: 100
            }
        );
        // The spread is usually 5% (3.8% net): 382k, however wide it is now.
        assert!(skipped(buy(336_000.0, 110_000.0, Some(1.05), &cfg)));
        // Usually wider than now: the margin now counts.
        assert!(matches!(
            buy(336_000.0, 110_000.0, Some(1.3), &cfg),
            BuyDecision::Buy { .. }
        ));
        assert!(skipped(buy(168_000.0, 110_000.0, Some(1.3), &cfg)));
        // No market data, so no expected profit: placed as before. 0 = off.
        assert!(matches!(
            decide_buy(
                "X",
                None,
                100_000.0,
                10,
                None,
                None,
                None,
                Exposure::default(),
                128,
                &cfg
            ),
            BuyDecision::Buy { .. }
        ));
        let off = BuyGateConfig {
            min_order_profit: 0.0,
            ..cfg
        };
        assert!(matches!(
            buy(168_000.0, 110_000.0, Some(1.05), &off),
            BuyDecision::Buy { .. }
        ));
    }

    #[test]
    fn outbid_recommendation_joins_the_top_bid() {
        let d = decide_buy(
            "X",
            None,
            100_000.0,
            10,
            Some(q(100_500.0, 110_000.0, 168_000.0)),
            None,
            None,
            Exposure::default(),
            128,
            &cfg(),
        );
        assert_eq!(
            d,
            BuyDecision::Buy {
                price_per_unit: 100_500.1,
                amount: 50
            }
        );
    }

    #[test]
    fn skip_list_shards_essences_and_exposure() {
        let m = Some(q(99_000.0, 110_000.0, 168_000.0));
        for (name, tag) in [
            ("Refined Tungsten", Some("REFINED_TUNGSTEN")),
            ("Packmaster Shard", None),
            ("Wither Essence", Some("ESSENCE_WITHER")),
        ] {
            assert!(
                matches!(
                    decide_buy(
                        name,
                        tag,
                        100_000.0,
                        10,
                        m,
                        None,
                        None,
                        Exposure::default(),
                        128,
                        &cfg()
                    ),
                    BuyDecision::Skip(_)
                ),
                "{name}"
            );
        }
        // Dragon shards are normal bazaar items, by name and by id.
        assert!(matches!(
            decide_buy(
                "Power Dragon Shard",
                None,
                100_000.0,
                10,
                m,
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Buy { .. }
        ));
        assert!(matches!(
            decide_buy(
                "Power Dragon Shard",
                Some("SHARD_POWER_DRAGON"),
                100_000.0,
                10,
                m,
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Buy { .. }
        ));
        let held = Exposure {
            held_units: 4,
            avg_cost: Some(120_000.0),
            ..Default::default()
        };
        assert!(matches!(
            decide_buy("X", None, 100_000.0, 10, m, None, None, held, 128, &cfg()),
            BuyDecision::Skip(_)
        ));
        let held_same_price = Exposure {
            held_units: 4,
            avg_cost: Some(100_500.0),
            ..Default::default()
        };
        assert!(matches!(
            decide_buy(
                "X",
                None,
                100_000.0,
                10,
                m,
                None,
                None,
                held_same_price,
                128,
                &cfg()
            ),
            BuyDecision::Buy { .. }
        ));
        let open = Exposure {
            open_buy: true,
            ..Default::default()
        };
        assert!(matches!(
            decide_buy("X", None, 100_000.0, 10, m, None, None, open, 128, &cfg()),
            BuyDecision::Skip(_)
        ));
    }

    #[test]
    fn only_attribute_shards_are_skipped_real_product_ids() {
        // Product ids from Hypixel's /v2/skyblock/bazaar.
        for tag in [
            "SHARD_POWER_DRAGON",
            "SHARD_APEX_DRAGON",
            "SHARD_KOMODO_DRAGON",
        ] {
            assert!(
                !is_attribute_shard("Some Dragon Shard", Some(tag)),
                "{tag}: dragon shard, kept"
            );
        }
        for tag in [
            "GLACITE_SHARD",
            "PRISMARINE_SHARD",
            "ENCHANTED_PRISMARINE_SHARD",
            "METEOR_SHARD",
            "SPOOKY_SHARD",
        ] {
            assert!(
                !is_attribute_shard("Glacite Shard", Some(tag)),
                "{tag}: plain item, kept"
            );
        }
        for tag in [
            "SHARD_PACKMASTER",
            "SHARD_DRAGONFLY",
            "SHARD_DRACONIC",
            "SHARD_ZEALOT",
            "shard_packmaster",
        ] {
            assert!(
                is_attribute_shard("Packmaster Shard", Some(tag)),
                "{tag}: attribute shard, skipped"
            );
        }
        // Without an id: the name decides, the same way.
        assert!(is_attribute_shard("§5Packmaster Shard", None));
        assert!(is_attribute_shard("Dragonfly Shard", None));
        assert!(!is_attribute_shard("Apex Dragon Shard", None));
        assert!(!is_attribute_shard("Glacite Shard", None));
        assert!(!is_attribute_shard("Enchanted Prismarine Shard", None));
        assert!(!is_attribute_shard("Enchanted Diamond", None));
        // Through decide_buy with the id the live path resolves.
        let m = Some(q(99_000.0, 110_000.0, 168_000.0));
        assert!(matches!(
            decide_buy(
                "Apex Dragon Shard",
                Some("SHARD_APEX_DRAGON"),
                100_000.0,
                10,
                m,
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Buy { .. }
        ));
        assert!(matches!(
            decide_buy(
                "Glacite Shard",
                Some("GLACITE_SHARD"),
                100_000.0,
                10,
                m,
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Buy { .. }
        ));
        assert!(matches!(
            decide_buy(
                "Packmaster Shard",
                Some("SHARD_PACKMASTER"),
                100_000.0,
                10,
                m,
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Skip(_)
        ));
    }

    #[test]
    fn one_unit_over_the_order_cap_is_not_bought() {
        let m = Some(q(15_700_000.0, 17_000_000.0, 168_000.0));
        assert!(matches!(
            decide_buy(
                "First Master Star",
                None,
                15_730_000.0,
                1,
                m,
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Skip(_)
        ));
        assert!(matches!(
            decide_buy(
                "First Master Star",
                None,
                15_730_000.0,
                1,
                None,
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Skip(_)
        ));
        // Outbid to just over the cap: skipped too.
        let m = Some(q(15_000_000.0, 17_000_000.0, 168_000.0));
        assert!(matches!(
            decide_buy(
                "X",
                None,
                14_900_000.0,
                1,
                m,
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Skip(_)
        ));
        // Just under it: one unit.
        let m = Some(q(14_000_000.0, 15_500_000.0, 168_000.0));
        assert_eq!(
            decide_buy(
                "X",
                None,
                14_000_000.0,
                1,
                m,
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Buy {
                price_per_unit: 14_000_000.0,
                amount: 1
            }
        );
        // No market data: Coflnet's amount, cut to the cap.
        assert_eq!(
            decide_buy(
                "X",
                None,
                4_000_000.0,
                10,
                None,
                None,
                None,
                Exposure::default(),
                128,
                &cfg()
            ),
            BuyDecision::Buy {
                price_per_unit: 4_000_000.0,
                amount: 3
            }
        );
    }

    #[test]
    fn a_book_that_does_not_fit_the_recommendation_is_not_followed() {
        // 2M recommended, but the quote is another product's at 10M.
        let m = Some(q(10_000_000.0, 11_000_000.0, 168_000.0));
        assert!(matches!(
            decide_buy(
                "Legion I",
                None,
                2_000_000.0,
                1,
                m,
                None,
                None,
                Exposure::default(),
                30,
                &cfg()
            ),
            BuyDecision::Skip(_)
        ));
    }

    #[test]
    fn without_market_data_coflnet_price_and_amount_are_kept() {
        let d = decide_buy(
            "X",
            None,
            100_000.0,
            10,
            None,
            None,
            None,
            Exposure::default(),
            128,
            &cfg(),
        );
        assert_eq!(
            d,
            BuyDecision::Buy {
                price_per_unit: 100_000.0,
                amount: 10
            }
        );
    }
}

use serde::{Deserialize, Serialize};

/// Represents a flip recommendation from Coflnet
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Flip {
    #[serde(rename = "itemName")]
    pub item_name: String,

    #[serde(rename = "startingBid")]
    pub starting_bid: u64,

    #[serde(rename = "target")]
    pub target: u64,

    #[serde(default)]
    pub finder: Option<String>,

    #[serde(rename = "profitPerc", default)]
    pub profit_perc: Option<f64>,

    /// Suggested buy time from COFL (grace-period end). Supports RFC3339 string,
    /// unix seconds, or unix milliseconds.
    #[serde(
        rename = "purchaseAt",
        default,
        deserialize_with = "deserialize_optional_timestamp_millis"
    )]
    pub purchase_at_ms: Option<i64>,

    #[serde(
        default,
        alias = "auctionUuid",
        alias = "auction_uuid",
        alias = "auctionId",
        alias = "id"
    )]
    pub uuid: Option<String>,

    /// Listing recommendation from the private finder ("this item is really
    /// worth X") — used to auto-list finder-bought items when COFL doesn't
    /// list them first. Never present on COFL flips.
    #[serde(default, rename = "listAt")]
    pub list_at: Option<u64>,
}

/// Read `purchaseAt` out of a RAW json flip, with the same rules as
/// [`deserialize_optional_timestamp_millis`].
///
/// The finder feed is parsed field-by-field (not via serde) in both
/// `main.rs`'s FinderWS loop and `websocket/client.rs`, and BOTH hardcoded
/// `purchase_at_ms: None`. So the finder could send a perfect `purchaseAt` and
/// the bot would still log "no purchaseAt" and blind-spam the whole grace
/// window — which is exactly what happened from 2026-07-23 onward.
pub fn purchase_at_from_json(flip: &serde_json::Value) -> Option<i64> {
    let v = flip.get("purchaseAt")?;
    if v.is_null() {
        return None;
    }
    // Below this it is unix SECONDS, above it milliseconds.
    const MS_CUTOFF: i64 = 1_000_000_000_000;
    let scale = |i: i64| {
        if i > MS_CUTOFF {
            i
        } else {
            i.saturating_mul(1000)
        }
    };
    if let Some(i) = v.as_i64() {
        return Some(scale(i));
    }
    if let Some(s) = v.as_str() {
        if let Ok(i) = s.parse::<i64>() {
            return Some(scale(i));
        }
        return chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.timestamp_millis());
    }
    None
}

fn deserialize_optional_timestamp_millis<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(value) = value else {
        return Ok(None);
    };

    match value {
        serde_json::Value::Number(n) => {
            if let Some(v) = n.as_i64() {
                // Treat values above this as milliseconds; smaller values are unix seconds.
                if v > 1_000_000_000_000 {
                    Ok(Some(v))
                } else {
                    Ok(Some(v.saturating_mul(1000)))
                }
            } else {
                Err(D::Error::custom("invalid numeric purchaseAt"))
            }
        }
        serde_json::Value::String(s) => {
            if let Ok(v) = s.parse::<i64>() {
                // Treat values above this as milliseconds; smaller values are unix seconds.
                if v > 1_000_000_000_000 {
                    return Ok(Some(v));
                }
                return Ok(Some(v.saturating_mul(1000)));
            }
            chrono::DateTime::parse_from_rfc3339(&s)
                .map(|dt| Some(dt.timestamp_millis()))
                .map_err(|e| D::Error::custom(format!("invalid purchaseAt timestamp: {}", e)))
        }
        other => Err(D::Error::custom(format!(
            "invalid purchaseAt type: {:?}",
            other
        ))),
    }
}

/// Represents a bazaar flip recommendation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BazaarFlipRecommendation {
    #[serde(rename = "itemName", alias = "item", alias = "name")]
    pub item_name: String,

    #[serde(rename = "itemTag", default)]
    pub item_tag: Option<String>,

    #[serde(default)]
    pub amount: u64,

    #[serde(
        rename = "pricePerUnit",
        alias = "price",
        alias = "unitPrice",
        deserialize_with = "deserialize_price"
    )]
    pub price_per_unit: f64,

    #[serde(rename = "totalPrice", default)]
    pub total_price: Option<f64>,

    #[serde(rename = "isBuyOrder", alias = "isBuy", default)]
    pub is_buy_order: bool,

    /// COFL sends "isSell" (the inverse of isBuyOrder). Captured here so callers can
    /// override `is_buy_order` when only `isSell` is present in the payload.
    #[serde(rename = "isSell", default)]
    pub is_sell: Option<bool>,
}

/// Deserialize a price value that may be either a JSON number or a comma-formatted string
/// (e.g. "1,544,775.5" or "333"). Strips commas before parsing.
fn deserialize_price<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    use serde::de::Error;
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Number(n) => {
            n.as_f64().ok_or_else(|| D::Error::custom("invalid number"))
        }
        serde_json::Value::String(s) => {
            let clean: String = s.chars().filter(|&c| c != ',').collect();
            clean
                .parse::<f64>()
                .map_err(|e| D::Error::custom(format!("invalid price string: {}", e)))
        }
        other => Err(D::Error::custom(format!(
            "expected number or string for price, got {:?}",
            other
        ))),
    }
}

impl BazaarFlipRecommendation {
    pub fn calculate_total_price(&self) -> f64 {
        self.total_price
            .unwrap_or(self.price_per_unit * self.amount as f64)
    }

    /// Returns the effective buy-order flag, preferring `isSell` (negated) when
    /// `isBuyOrder`/`isBuy` was not explicitly sent by COFL (i.e. both default to false).
    /// Matches TypeScript parseBazaarFlipJson: `isBuyOrder = !data.isSell` when `isSell` present.
    pub fn effective_is_buy_order(&self) -> bool {
        if let Some(is_sell) = self.is_sell {
            !is_sell
        } else {
            self.is_buy_order
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BotState, Flip};

    #[test]
    fn test_flip_purchase_at_rfc3339_deserialization() {
        let value = serde_json::json!({
            "itemName": "Test Item",
            "startingBid": 1000,
            "target": 2000,
            "id": "abc",
            "purchaseAt": "2026-03-02T13:00:20Z"
        });
        let flip: Flip = serde_json::from_value(value).expect("flip should deserialize");
        assert_eq!(flip.purchase_at_ms, Some(1_772_456_420_000));
    }

    #[test]
    fn test_flip_purchase_at_unix_seconds_deserialization() {
        let value = serde_json::json!({
            "itemName": "Test Item",
            "startingBid": 1000,
            "target": 2000,
            "id": "abc",
            "purchaseAt": 1_772_456_420
        });
        let flip: Flip = serde_json::from_value(value).expect("flip should deserialize");
        assert_eq!(flip.purchase_at_ms, Some(1_772_456_420_000));
    }

    #[test]
    fn test_allows_commands_only_when_idle_or_grace_period() {
        assert!(BotState::Idle.allows_commands());
        assert!(BotState::GracePeriod.allows_commands());
        assert!(!BotState::Bazaar.allows_commands());
        assert!(!BotState::Selling.allows_commands());
        assert!(!BotState::Purchasing.allows_commands());
    }

    #[test]
    fn ah_countdown_never_cuts_off_an_auction_house_workflow() {
        for state in [
            BotState::Startup,
            BotState::Purchasing,
            BotState::Claiming,
            BotState::ClaimingPurchased,
            BotState::ClaimingSold,
            BotState::CancellingAuction,
        ] {
            assert!(!state.yields_to_ah_countdown(), "{state:?}");
        }
        for state in [
            BotState::Idle,
            BotState::Bazaar,
            BotState::ManagingOrders,
            BotState::InstaSelling,
            BotState::SellingInventoryBz,
        ] {
            assert!(state.yields_to_ah_countdown(), "{state:?}");
        }
    }
}

/// Bot state enum
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotState {
    Startup,
    Idle,
    Purchasing,
    Bazaar,
    Selling,
    Claiming,
    GracePeriod,
    ClaimingPurchased,
    ClaimingSold,
    /// Step 2/4 of startup: cancelling old bazaar orders via /bz → Manage Orders
    ManagingOrders,
    /// Step 1/4 of startup: checking cookie status via /sbmenu
    CheckingCookie,
    /// Buying a booster cookie via /bz Booster Cookie → Buy Instantly
    BuyingCookie,
    /// Instaselling a dominant inventory item via /bz → Sell Instantly to free space
    InstaSelling,
    /// Cancelling an active auction via Manage Auctions
    CancellingAuction,
    /// Selling whole inventory instantly via /bz → slot 47 → slot 11
    SellingInventoryBz,
}

impl BotState {
    /// Returns true if the bot can accept flip/trade commands.
    ///
    /// Matches TypeScript frikadellen-baf command-queue safety: only "idle"
    /// style states may accept new commands while GUI workflows are active.
    pub fn allows_commands(&self) -> bool {
        matches!(self, BotState::Idle | BotState::GracePeriod)
    }

    /// Whether COFL's "flips in 10 seconds" countdown may cut this workflow off
    /// (forget the open window and drop to Idle) to free the bot for AH flips.
    ///
    /// Auction House workflows are never cut off. Their next window is usually
    /// already in flight when the countdown lands: on 2026-12-01 a claim clicked
    /// an expired auction, the countdown forced Idle 52 ms later, and the
    /// claim's "BIN Auction View" then opened while Idle and was run through the
    /// buy flow, which pre-clicked a confirm window that never opened. That click
    /// into a non-existent container was followed by a 30-day Watchdog ban.
    /// These flows finish in a second or two, long before the flips arrive.
    pub fn yields_to_ah_countdown(&self) -> bool {
        !matches!(
            self,
            BotState::Startup
                | BotState::Purchasing
                | BotState::Claiming
                | BotState::ClaimingPurchased
                | BotState::ClaimingSold
                | BotState::CancellingAuction
        )
    }
}

/// Command priority levels
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommandPriority {
    Critical = 1,
    High = 2,
    Normal = 3,
    Low = 4,
}

/// Represents a queued command
#[derive(Debug, Clone)]
pub struct QueuedCommand {
    pub id: uuid::Uuid,
    pub priority: CommandPriority,
    pub command_type: CommandType,
    pub queued_at: std::time::Instant,
    pub interruptible: bool,
}

/// Identifies a specific bazaar order for targeted cancellation.
///
/// Used both by the web GUI's per-order cancel button and by COFL's
/// `cancelOrder` message. `price_per_unit`, when present, disambiguates
/// between multiple same-side orders for the same item by selecting the one
/// whose in-game unit price is closest to this value.
#[derive(Debug, Clone)]
pub struct BazaarOrderTarget {
    pub item_name: String,
    pub is_buy: bool,
    pub price_per_unit: Option<f64>,
}

/// A finder-driven relist instruction: cancel the active listing at
/// `old_starting_bid` and immediately list the returned item at
/// `new_starting_bid`. Computation stays on the finder; the mod only executes
/// the cancel and re-list through its normal AH flows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelistSpec {
    pub item_name: String,
    /// Price of the active listing to find in Manage Auctions. `0` means the
    /// caller must resolve it from the active-auctions snapshot by name.
    pub old_starting_bid: u64,
    pub new_starting_bid: u64,
    pub duration_hours: u64,
    pub item_id: Option<String>,
    pub priced_count: u32,
}

/// Types of commands
#[derive(Debug, Clone)]
pub enum CommandType {
    BazaarBuyOrder {
        item_name: String,
        item_tag: Option<String>,
        amount: u64,
        price_per_unit: f64,
    },
    BazaarSellOrder {
        item_name: String,
        item_tag: Option<String>,
        amount: u64,
        price_per_unit: f64,
    },
    PurchaseAuction {
        flip: Flip,
        /// Monotonic local time when the flip arrived from COFL/the finder.
        /// Buy speed is the full receive → "Putting coins in escrow" elapsed time.
        received_at: std::time::Instant,
    },
    SendChat {
        message: String,
    },
    ClaimSoldItem,
    ClaimPurchasedItem,
    CheckCookie,
    DiscoverOrders,
    ExecuteOrders,
    SellToAuction {
        item_name: String,
        starting_bid: u64,
        duration_hours: u64,
        /// Mineflayer inventory slot (9-44) from COFL createAuction message
        item_slot: Option<u64>,
        /// ExtraAttributes.id from COFL for item identity verification
        item_id: Option<String>,
        /// Stack size `starting_bid` was priced for. The finder prices the whole
        /// held stack (`listAt` for a 32x stack is the 32x price) and sends that
        /// count; COFL `createAuction` and manual listings price ONE item, so 1.
        /// The lister only lists a slot whose count equals this value.
        priced_count: u32,
    },
    /// Trigger a bazaar order management cycle.
    /// When `cancel_open` is true (startup), all open orders are cancelled in addition
    /// to collecting filled ones. When false (order-fill triggered), only filled orders
    /// are collected and open orders are left untouched.
    /// When `target_item` is set, only that specific order is cancelled (used by the
    /// web GUI's individual cancel button and by COFL's `cancelOrder` message).
    ManageOrders {
        cancel_open: bool,
        /// When set, only the matching order is cancelled instead of all open orders.
        target_item: Option<BazaarOrderTarget>,
    },
    // Advanced commands matching TypeScript BAF.ts
    ClickSlot {
        slot: i16,
    },
    SwapProfile {
        profile_name: String,
    },
    AcceptTrade {
        player_name: String,
    },
    /// Cancel an active auction via the Manage Auctions GUI.
    /// Identifies the auction by item_name + starting_bid for accuracy.
    CancelAuction {
        item_name: String,
        starting_bid: i64,
    },
    /// Cancel an active auction and immediately re-list the returned item at a
    /// new price (finder-driven dynamic relisting).
    RelistAuction {
        spec: RelistSpec,
    },
    /// Sell entire inventory instantly via /bz → "Sell Inventory Now" (slot 47)
    /// → "Selling whole inventory" (slot 11).
    SellInventoryBz,
    /// Return the bot to its "home" island: the configured friend's island via
    /// `/visit <friend>` + slot-11 click when `visitfriend` is active, otherwise
    /// the bot's own island via `/is`.
    GoToIsland,
}

impl CommandType {
    /// Short human-readable label for logging (avoids dumping full Debug structs).
    pub fn display_name(&self) -> &'static str {
        match self {
            CommandType::BazaarBuyOrder { .. } => "bazaar buy order",
            CommandType::BazaarSellOrder { .. } => "bazaar sell order",
            CommandType::PurchaseAuction { .. } => "purchasing flip",
            CommandType::SendChat { .. } => "chat command",
            CommandType::ClaimSoldItem => "claiming sold item",
            CommandType::ClaimPurchasedItem => "claiming purchased item",
            CommandType::CheckCookie => "checking cookie",
            CommandType::DiscoverOrders => "discovering orders",
            CommandType::ExecuteOrders => "executing orders",
            CommandType::SellToAuction { .. } => "selling to auction",
            CommandType::ManageOrders { .. } => "managing orders",
            CommandType::ClickSlot { .. } => "clicking slot",
            CommandType::SwapProfile { .. } => "swapping profile",
            CommandType::AcceptTrade { .. } => "accepting trade",
            CommandType::CancelAuction { .. } => "cancelling auction",
            CommandType::RelistAuction { .. } => "relisting auction",
            CommandType::SellInventoryBz => "selling inventory via bazaar",
            CommandType::GoToIsland => "returning to island",
        }
    }
}

/// Window types that can be opened
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowType {
    BazaarSearch,
    BazaarItemDetail,
    BazaarOrderCreation,
    BinAuctionView,
    ConfirmPurchase,
    ManageOrders,
    Storage,
    Other(String),
}

/// Represents an item in inventory or GUI
#[derive(Debug, Clone)]
pub struct ItemStack {
    pub name: String,
    pub count: u32,
    pub slot: usize,
    pub nbt: Option<serde_json::Value>,
}

impl ItemStack {
    pub fn skyblock_id(&self) -> Option<String> {
        self.nbt
            .as_ref()
            .and_then(|nbt| nbt.get("ExtraAttributes"))
            .and_then(|ea| ea.get("id"))
            .and_then(|id| id.as_str())
            .map(|s| s.to_string())
    }
}

#[cfg(test)]
mod purchase_at_json_tests {
    use super::*;
    use serde_json::json;

    /// Regression: both finder-feed paths built the Flip by hand and hardcoded
    /// `purchase_at_ms: None`, so a correct `purchaseAt` on the wire was silently
    /// dropped and the bot blind-spammed the entire 20s grace window.
    #[test]
    fn reads_the_field_the_finder_actually_sends() {
        // The finder sends epoch MILLISECONDS as a JSON integer.
        let f = json!({"uuid": "u", "purchaseAt": 1_786_555_365_735i64});
        assert_eq!(purchase_at_from_json(&f), Some(1_786_555_365_735));
    }

    #[test]
    fn null_and_absent_both_mean_buy_now() {
        assert_eq!(purchase_at_from_json(&json!({"uuid": "u"})), None);
        assert_eq!(
            purchase_at_from_json(&json!({"uuid": "u", "purchaseAt": serde_json::Value::Null})),
            None
        );
    }

    #[test]
    fn seconds_and_rfc3339_still_work() {
        // COFL has sent all three shapes over time.
        assert_eq!(
            purchase_at_from_json(&json!({"purchaseAt": 1_786_555_365i64})),
            Some(1_786_555_365_000)
        );
        assert_eq!(
            purchase_at_from_json(&json!({"purchaseAt": "2026-03-18T12:36:16.208Z"})),
            Some(1_773_837_376_208)
        );
    }
}

/// Read a non-negative integer from a JSON number or numeric string.
fn json_u64(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
        .or_else(|| {
            value
                .as_str()
                .and_then(|s| s.trim().replace(',', "").parse::<u64>().ok())
        })
}

fn first_json_u64(item: &serde_json::Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| item.get(*key).and_then(json_u64))
        .filter(|v| *v > 0)
}

/// Parse one item from a finder `relistInstructions` message.
///
/// Accepted shape (the canonical finder protocol):
/// `{"name": "...", "oldStartingBid": 100, "listAt": 90, "count": 1, "id": "..."}`
/// For convenience `startingBid`/`starting_bid` is accepted as the old price
/// when a new price is present in `listAt`/`newStartingBid`.
pub fn parse_relist_instruction(
    item: &serde_json::Value,
    default_duration_hours: u64,
) -> Option<RelistSpec> {
    let raw_name = item
        .get("name")
        .or_else(|| item.get("itemName"))
        .or_else(|| item.get("item_name"))
        .and_then(|v| v.as_str())?
        .trim();
    if raw_name.is_empty() {
        return None;
    }
    let item_name = crate::utils::remove_minecraft_colors(raw_name)
        .trim()
        .to_string();
    if item_name.is_empty() {
        return None;
    }
    let new_starting_bid = first_json_u64(
        item,
        &[
            "listAt",
            "list_at",
            "newStartingBid",
            "new_starting_bid",
            "newListAt",
            "new_list_at",
            "relistAt",
            "relist_at",
            "newPrice",
            "targetPrice",
        ],
    )?;
    // `startingBid`/`starting_bid` is the active listing price only alongside a
    // distinct new-price field; when the new price itself came from listAt it
    // unambiguously names the old listing.
    let old_starting_bid = first_json_u64(
        item,
        &[
            "oldStartingBid",
            "old_starting_bid",
            "currentStartingBid",
            "current_starting_bid",
            "oldListAt",
            "old_list_at",
            "oldPrice",
            "currentPrice",
            "startingBid",
            "starting_bid",
        ],
    )
    .unwrap_or(0);
    let duration_hours = first_json_u64(item, &["durationHours", "duration_hours", "duration"])
        .unwrap_or(default_duration_hours)
        .clamp(1, 168);
    let item_id = item
        .get("id")
        .or_else(|| item.get("itemId"))
        .or_else(|| item.get("item_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(RelistSpec {
        item_name,
        old_starting_bid,
        new_starting_bid,
        duration_hours,
        item_id,
        priced_count: list_instruction_count(item),
    })
}

/// Stack size a finder `listInstructions` item was priced for. The finder
/// prices the whole held stack and sends it as `count`; older finders omit it,
/// which means the price is for one item.
pub fn list_instruction_count(item: &serde_json::Value) -> u32 {
    item.get("count")
        .and_then(|c| c.as_u64().or_else(|| c.as_f64().map(|f| f as u64)))
        .filter(|&c| c >= 1)
        .map(|c| c.min(u32::MAX as u64) as u32)
        .unwrap_or(1)
}

/// Per-listing duration from a finder `listInstructions` item, falling back to
/// the configured static duration. Clamped to Hypixel's 1..168h range.
pub fn list_instruction_duration(item: &serde_json::Value, default_hours: u64) -> u64 {
    item.get("durationHours")
        .or_else(|| item.get("duration_hours"))
        .or_else(|| item.get("duration"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_f64().filter(|f| *f >= 1.0).map(|f| f as u64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .unwrap_or(default_hours)
        .clamp(1, 168)
}

#[cfg(test)]
mod list_instruction_duration_tests {
    use super::list_instruction_duration;
    use serde_json::json;

    #[test]
    fn reads_dynamic_duration_and_falls_back() {
        assert_eq!(
            list_instruction_duration(&json!({"durationHours": 2}), 6),
            2
        );
        assert_eq!(
            list_instruction_duration(&json!({"durationHours": "24"}), 6),
            24
        );
        assert_eq!(
            list_instruction_duration(&json!({"duration_hours": 0}), 6),
            1
        );
        assert_eq!(list_instruction_duration(&json!({}), 6), 6);
    }
}

#[cfg(test)]
mod list_instruction_count_tests {
    use super::list_instruction_count;
    use serde_json::json;

    #[test]
    fn reads_finder_count() {
        assert_eq!(
            list_instruction_count(&json!({"listAt": 22885000, "count": 32})),
            32
        );
        assert_eq!(list_instruction_count(&json!({"count": 32.0})), 32);
    }

    #[test]
    fn missing_or_zero_count_is_one() {
        assert_eq!(list_instruction_count(&json!({"listAt": 5})), 1);
        assert_eq!(list_instruction_count(&json!({"count": 0})), 1);
        assert_eq!(list_instruction_count(&json!({"count": "32"})), 1);
    }
}

#[cfg(test)]
mod relist_instruction_tests {
    use super::parse_relist_instruction;
    use serde_json::json;

    #[test]
    fn parses_canonical_relist_instruction() {
        let spec = parse_relist_instruction(
            &json!({
                "name": "§6Hyperion",
                "id": "HYPERION",
                "oldStartingBid": 100_000_000u64,
                "listAt": 95_000_000u64,
                "count": 1,
                "durationHours": 12
            }),
            24,
        )
        .expect("spec");
        assert_eq!(spec.item_name, "Hyperion");
        assert_eq!(spec.old_starting_bid, 100_000_000);
        assert_eq!(spec.new_starting_bid, 95_000_000);
        assert_eq!(spec.duration_hours, 12);
        assert_eq!(spec.item_id.as_deref(), Some("HYPERION"));
        assert_eq!(spec.priced_count, 1);
    }

    #[test]
    fn starting_bid_alongside_list_at_is_the_old_price() {
        let spec = parse_relist_instruction(
            &json!({
                "name": "Some Item",
                "startingBid": 50_000_000u64,
                "listAt": 47_500_000u64
            }),
            24,
        )
        .expect("spec");
        assert_eq!(spec.old_starting_bid, 50_000_000);
        assert_eq!(spec.new_starting_bid, 47_500_000);
        assert_eq!(spec.duration_hours, 24);
    }

    #[test]
    fn missing_new_price_is_rejected() {
        assert!(parse_relist_instruction(&json!({"name": "X", "startingBid": 5}), 24).is_none());
        assert!(parse_relist_instruction(&json!({"listAt": 5}), 24).is_none());
    }
}

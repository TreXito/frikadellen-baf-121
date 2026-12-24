use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Serde helpers that serialize `None` as `""` and deserialize `""` as `None`.
/// This ensures optional string config fields always appear in the saved TOML file
/// so users can see and edit them without needing to know the field names.
mod opt_string_as_empty {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(value: &Option<String>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(value.as_deref().unwrap_or(""))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(if s.is_empty() { None } else { Some(s) })
    }
}

/// Serde helpers that serialize `None` as `0.0` and deserialize `0.0` (or any non-positive value) as `None`.
/// Used for `multi_switch_time` so the field appears in config.toml with a clear "disabled" value.
/// Note: negative values are also treated as `None` (disabled) since negative hours make no sense.
mod opt_f64_as_zero {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_f64(value.unwrap_or(0.0))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let f = f64::deserialize(deserializer)?;
        Ok(if f <= 0.0 { None } else { Some(f) })
    }
}

/// Per-account SOCKS5 proxy override (see [`Config::account_proxies`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AccountProxy {
    /// Proxy server address in `host:port` format, e.g. `"121.124.241.211:3313"`.
    /// An empty string explicitly disables the proxy for this account.
    #[serde(default, with = "opt_string_as_empty")]
    pub address: Option<String>,

    /// Proxy credentials in `username:password` format. Leave empty if the
    /// proxy requires no authentication.
    #[serde(default, with = "opt_string_as_empty")]
    pub credentials: Option<String>,
}

impl AccountProxy {
    /// Returns the proxy username parsed from `credentials` (`"user:pass"` → `"user"`).
    pub fn username(&self) -> Option<String> {
        let creds = self.credentials.as_deref()?;
        Some(creds.split(':').next().unwrap().to_string())
    }

    /// Returns the proxy password parsed from `credentials` (`"user:pass"` → `"pass"`).
    pub fn password(&self) -> Option<String> {
        let creds = self.credentials.as_deref()?;
        let colon_pos = creds.find(':')?;
        Some(creds[colon_pos + 1..].to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    // ═══════════════════════════ Account ═══════════════════════════
    /// Ingame Minecraft username(s). Supports multiple comma-separated accounts:
    /// `ingame_name = "Account1"` for a single account, or
    /// `ingame_name = "Account1,Account2"` for automatic switching.
    #[serde(default)]
    pub ingame_name: Option<String>,

    /// Time in hours after which the bot switches to the next account in `ingame_name`.
    /// Only used when multiple accounts are specified. E.g. `multi_switch_time = 12.0`
    /// means switch accounts every 12 hours. Set to `0` to disable automatic switching.
    #[serde(default, with = "opt_f64_as_zero")]
    pub multi_switch_time: Option<f64>,

    // ═══════════════════════ Coflnet connection ════════════════════
    #[serde(default = "default_websocket_url")]
    pub websocket_url: String,

    /// Multisocket: extra Coflnet modsocket URLs to connect in parallel with
    /// `websocket_url` (e.g. regional servers like "us-sky.coflnet.com/modsocket").
    /// Each extra socket uses the same player/session; auction flips from all
    /// sockets are merged and deduped by UUID, so whichever socket delivers a
    /// flip first wins. Secondary sockets only contribute auction flips — chat,
    /// commands and bazaar flips still come from the primary socket alone.
    /// Empty (the default) = classic single-socket behaviour.
    #[serde(default)]
    pub multisocket_urls: Vec<String>,

    // ═══════════════════ Private finder (baf-flip-finder) ══════════
    /// baf-flip-finder websocket feed (e.g. "ws://192.168.0.250:15101").
    /// When set, flips found by the private finder are bought through the
    /// same pipeline as COFL flips (deduped by auction UUID, first source
    /// wins). The flip's `target` is used for listing, like COFL targets.
    #[serde(default)]
    pub finder_ws_url: Option<String>,

    /// Token from the finder's data/ws-config.json.
    #[serde(default)]
    pub finder_ws_token: Option<String>,

    /// Report this account's live purse to the FINDER sockets (finder_ws_url /
    /// multisocket_urls) so it can size flips to the account — a low-purse
    /// account is fed small, fast, safe flips to grind up, a grown one gets the
    /// bigger fish. Sent ONLY to finder sockets, NEVER to the COFL websocket, so
    /// no purse ever leaves the machine to a third party. Default OFF: enable it
    /// only on your own accounts pointed at your own finder.
    #[serde(default)]
    pub finder_report_purse: bool,

    /// In finder-only mode COFL never sends createAuction, so nothing lists the
    /// items the bot buys or reclaims from expired auctions. When enabled the
    /// bot uploads its inventory to the finder every minute and lists what the
    /// finder prices (its listing recommendation). Safe: only items the finder
    /// can value as sellable AH items are listed; blacklist ids in the finder
    /// config to exclude any. Default on.
    #[serde(default = "default_true")]
    pub finder_auto_list: bool,

    // ═══════════════════════ Auto-relist blocklist ═════════════════
    /// SkyBlock item IDs which the private finder must never automatically
    /// relist (for example, `JUJU_SHORTBOW`). This only affects finder-driven
    /// listing instructions; manual and ordinary COFL listings still work.
    /// Values are normalized to uppercase, sorted, and deduplicated on load.
    /// SkyBlock item IDs that must never be automatically relisted after a
    /// buy — for either COFL or finder flips (e.g. `HYPERION`, `TERMINATOR`).
    /// The item stays in inventory for manual handling. Values are normalized
    /// to uppercase, sorted, and deduplicated on load.
    #[serde(default = "default_do_not_relist_ids")]
    pub do_not_relist_ids: Vec<String>,

    /// Flip finders whose buys must never be automatically relisted. Matches
    /// the `finder` shown on the purchase webhook (the COFL finder, e.g.
    /// `craftcost`). Matching is punctuation/case-insensitive, so `craftcost`,
    /// `CRAFT_COST`, and `CraftCost` are equivalent.
    #[serde(default = "default_do_not_relist_finders")]
    pub do_not_relist_finders: Vec<String>,

    /// Profit ceiling (coins) for automatic relisting. When above 0, any flip
    /// whose expected profit (target − buy − AH fee) is at or above this value
    /// is NOT auto-relisted — big-ticket items are held for manual handling
    /// instead of being auto-dumped. Applies to both COFL and finder flips.
    #[serde(default = "default_do_not_relist_over_profit")]
    pub do_not_relist_over_profit: u64,

    // ═══════════════════════ Flip behaviour toggles ════════════════
    /// **Deprecated**: COFL now handles flip type selection automatically.
    /// Master switch for bazaar flipping. Defaults to true. Persisted so the web
    /// panel's Bazaar-flips toggle survives restarts (it was previously
    /// `skip_serializing`, which silently reset it to true on every load/save —
    /// the "config keeps going back to default" bug).
    #[serde(default = "default_true")]
    pub enable_bazaar_flips: bool,

    /// Master switch for auction-house flipping. Defaults to true. Persisted for
    /// the same reason as `enable_bazaar_flips` above.
    #[serde(default = "default_true")]
    pub enable_ah_flips: bool,

    /// When a purchased drill has parts installed (Fuel Tank / Drill Engine /
    /// Upgrade Module), call Jotraeline Greatforge via the Abiphone and pull the
    /// parts out before listing, so the parts and the stripped drill sell
    /// separately (often worth more than the assembled drill). Off by default.
    /// The workflow is deliberately slow and safe, waits for every GUI to load,
    /// opens no other menus, and only acts when the bought item is a drill that
    /// actually has removable parts. In finder-primary mode the periodic inventory
    /// upload re-lists the parts + stripped drill automatically afterwards.
    #[serde(default)]
    pub remove_drill_parts: bool,

    /// Enable fast-buy skip-click on predicted Confirm Purchase window.
    /// When true, the bot pre-clicks slot 11 (confirm) in the same TCP burst as
    /// the buy-click, saving one round-trip to the server.
    #[serde(default, alias = "fastbuy")]
    pub skip: bool,

    /// Bed skip: the `skip` pre-click for timed (grace-period) bed auctions.
    /// When true and COFL sent a `purchaseAt`, the bot sends one Buy click plus
    /// a Confirm click on the window it opens, in one burst, 15 ms after
    /// `purchaseAt` by the system clock, so the bed buy finishes in the tick the
    /// auction lifts instead of waiting a round trip for Confirm Purchase.
    /// Needs `bedtiming` and a verified Chrony clock. If a pair lands before
    /// the bed lifts, bed skip turns itself off and writes `bed_skip = false`,
    /// so it stays off until it is turned back on by hand. Defaults to `false`.
    #[serde(default, alias = "bedskip")]
    pub bed_skip: bool,

    /// Bed-timing mode for grace-period (bed) auctions.  When enabled the bot uses
    /// the COFL `purchaseAt` timestamp to start pre-clicking the bed slot
    /// `bed_pre_click_ms` before the grace period ends, instead of waiting for the
    /// item to become buyable.  Defaults to `true`.  (Formerly `freemoney`; the old
    /// name is still accepted via the serde alias for backward compatibility.)
    #[serde(default = "default_true", alias = "freemoney")]
    pub bedtiming: bool,

    // ═══════════════════════ Timing / delays ═══════════════════════
    /// Minimum delay between consecutive queued commands in milliseconds.
    /// Prevents back-to-back Hypixel interactions from overlapping.
    /// Default: 500ms.
    #[serde(default = "default_command_delay_ms")]
    pub command_delay_ms: u64,

    #[serde(default = "default_bed_spam_click_delay")]
    pub bed_spam_click_delay: u64,

    /// How many ms before the COFL `purchaseAt` deadline to start clicking (default: 30).
    /// Only used when `bedtiming = true`. Without bedtiming, bed spam starts immediately
    /// using `bed_spam_click_delay` and this value is ignored.
    #[serde(default = "default_bed_pre_click_ms")]
    pub bed_pre_click_ms: u64,

    /// Delay in milliseconds between consecutive auction listing commands
    /// (SellToAuction). Prevents Hypixel from kicking the bot with
    /// "Sending packets too fast!" during bulk listings. Default: 1500ms.
    #[serde(default = "default_auction_listing_delay_ms")]
    pub auction_listing_delay_ms: u64,

    // ═══════════════════════ Bazaar settings ═══════════════════════
    #[serde(default = "default_bazaar_order_check_interval_seconds")]
    pub bazaar_order_check_interval_seconds: u64,

    /// Legacy: 0 turns every age-based cancel and relist off. Any other value
    /// is no longer used for timing; buy orders use
    /// `bazaar_buy_order_max_minutes`, sell offers `bazaar_sell_relist_minutes`.
    #[serde(
        default = "default_bazaar_order_cancel_minutes_per_million",
        alias = "bazaar_order_cancel_minutes"
    )]
    pub bazaar_order_cancel_minutes_per_million: u64,

    /// Cancel an unfilled bazaar buy order after this many minutes (at least
    /// 5). Being outbid is no reason to cancel, and a partly filled order is
    /// collected and the rest kept open until this age. 0 = never.
    #[serde(default = "default_bazaar_buy_order_max_minutes")]
    pub bazaar_buy_order_max_minutes: u64,

    /// A sell offer is cancelled and put back lower only when it is at least
    /// this many minutes old and the market moved: someone offers lower
    /// (relist one tick under them) or Coflnet recommends ≥ 0.5% less. Never
    /// under break-even after tax while the lot is under 2 h old (then at most
    /// 5% under cost), at most 3 such relists per lot, then only the 2 h stale
    /// rule. 0 = only the 2 h stale rule.
    #[serde(default = "default_bazaar_sell_relist_minutes")]
    pub bazaar_sell_relist_minutes: u64,

    /// Bazaar sell tax rate as a percentage (e.g. 1.25 = 1.25%).
    /// Hypixel applies 1.25% by default. The Bazaar Flipper perk from the
    /// Community Shop reduces it by up to 0.25% (two levels × 0.125%).
    /// Set to 1.0 if you have the max perk level.
    #[serde(default = "default_bazaar_tax_rate")]
    pub bazaar_tax_rate: f64,

    // ═══════════════════ Auction / inventory / runtime ═════════════
    #[serde(default = "default_auction_duration_hours")]
    pub auction_duration_hours: u64,

    /// List items whose first sale was at most `new_item_max_age_days` ago at
    /// `new_item_lbin_undercut_percent` under the current lowest BIN instead
    /// of Coflnet's (median-based) price. New items lose value fast as players
    /// unlock them, so the median runs ahead of what sells. Never below the
    /// buy price plus AH fees; levelled pets and starred items keep Coflnet's
    /// price, since their lowest BIN is usually a cheaper variant.
    #[serde(default = "default_true")]
    pub new_item_lbin_relist: bool,
    #[serde(default = "default_new_item_max_age_days")]
    pub new_item_max_age_days: u64,
    #[serde(default = "default_new_item_lbin_undercut_percent")]
    pub new_item_lbin_undercut_percent: f64,

    /// Before listing, look up the cheapest comparable BIN (same tag,
    /// rarity, stars, pet level) on Coflnet's public API and list at
    /// max(Coflnet's price, that BIN − 1%), at most 10% above Coflnet's
    /// price. Only ever raises Coflnet's price; a failed lookup keeps it.
    #[serde(default = "default_true")]
    pub comparable_lbin_pricing: bool,

    /// Before listing, also look at the last 72 hours of sales of the same
    /// item on Coflnet's public API and list 2% under their median when that is
    /// 7% or more above Coflnet's price, at most 20%. Dyes Coflnet prices over 1.1x the
    /// median are listed 2% under it. Off from 100M up; a failed lookup
    /// changes nothing.
    #[serde(default = "default_true")]
    pub sold_median_pricing: bool,

    /// When the AH is full and a fresh flip with at least this estimated
    /// profit waits in the inventory, cancel the worst active listing
    /// (relisted twice, at the loss floor, or a slow category unsold 12 h)
    /// and list the flip instead. At most one swap per 5 minutes, never in
    /// the AH flip window. 0 turns it off.
    #[serde(default = "default_ah_slot_swap_flip_profit")]
    pub ah_slot_swap_flip_profit: u64,

    /// After each login (rest break or night), tidy the bazaar before AH
    /// flips start: collect filled orders, cancel undercut sell offers and
    /// outbid buy orders, re-offer the inventory's bazaar items at the top of
    /// the book and instasell the rest. Only with bazaar flips enabled.
    #[serde(default = "default_true")]
    pub startup_bazaar_cleanup: bool,
    /// AH flips with at least this expected profit are still bought during
    /// that cleanup (which then carries on).
    #[serde(default = "default_startup_cleanup_huge_flip_profit")]
    pub startup_cleanup_huge_flip_profit: u64,
    /// Use Hypixel's "Sell Inventory Now" for bazaar leftovers: in the login
    /// cleanup (items without a free order slot) and whenever more than
    /// `bazaar_max_inventory_stacks` inventory slots hold bazaar items. Off by default: that button sells
    /// EVERY bazaar-sellable item in the inventory, not only the leftovers, and at whatever price it
    /// gets.
    #[serde(default)]
    pub bazaar_instasell_leftovers: bool,

    /// Inventory slots of bazaar items at which the bot stops placing BUY
    /// orders and lists the stacks it holds after 2 minutes instead of 10. 0 = no cap.
    #[serde(default = "default_bazaar_max_inventory_stacks")]
    pub bazaar_max_inventory_stacks: usize,

    /// Bazaar BUY gates, checked against live bazaar prices before a Coflnet
    /// buy recommendation is placed (see src/bazaar_gates.rs). Net margin after tax of
    /// (lowest offer − 0.1) over the buy price, in percent: below the minimum
    /// is too thin, above the maximum looks manipulated.
    #[serde(default = "default_bz_min_margin")]
    pub bazaar_buy_min_margin_percent: f64,
    #[serde(default = "default_bz_max_margin")]
    pub bazaar_buy_max_margin_percent: f64,
    /// Minimum coins per hour the item's slower book side turns over.
    #[serde(default = "default_bz_min_turnover")]
    pub bazaar_buy_min_turnover_per_hour: u64,
    /// Skip when the mid price is more than this % above its 24 h median.
    #[serde(default = "default_bz_max_spike")]
    pub bazaar_buy_max_spike_percent: f64,
    /// Buy-order size as % of the item's hourly instasell volume (at least
    /// Coflnet's amount), capped by `bazaar_buy_max_order_value` and 2 stacks.
    #[serde(default = "default_bz_volume_share")]
    pub bazaar_buy_volume_share_percent: f64,
    #[serde(default = "default_bz_max_order_value")]
    pub bazaar_buy_max_order_value: u64,
    /// Product ids (REFINED_TUNGSTEN) or item names never bought. Attribute
    /// shards and essences are always skipped.
    #[serde(default = "frikadellen_default_bz_skip_items")]
    pub bazaar_buy_skip_items: Vec<String>,
    /// Product ids or item names sold at the market price whatever they cost:
    /// no break-even hold and no 5% loss limit. For lots you have given up on.
    #[serde(default)]
    pub bazaar_sell_at_market_items: Vec<String>,
    /// Product ids or item names never offered on the bazaar (worthless
    /// leftovers that would only take an order slot). They stay in the inventory.
    #[serde(default)]
    pub bazaar_never_sell_items: Vec<String>,
    /// Smallest expected profit of one buy order after tax: its final value
    /// times the lower of the net margin now and the 24 h median margin.
    /// Unknown without live market data; then the order is placed. 0 = off.
    #[serde(default = "default_bz_min_order_profit")]
    pub bazaar_min_order_profit: u64,
    /// The bot's own bazaar picks (src/bazaar_picker.rs): "log" = only log
    /// what it would order and how that would have gone, "off" = nothing.
    /// "on" is refused for now and logs only.
    #[serde(default = "default_bz_own_picks")]
    pub bazaar_own_picks: String,

    /// Only claim auctions this account listed itself. On a co-op profile the
    /// "Manage Auctions" GUI also lists what your co-op members put up, and
    /// both "Claim All" and the blind slot sweep happily collect their coins
    /// into *your* purse. With this on the bot never presses "Claim All" and
    /// only clicks slots it can attribute to itself (its own listing history,
    /// plus the account's auctions as reported by the Hypixel/Coflnet API).
    /// Anything it cannot attribute is left for the co-op member to claim.
    /// Default: false (claim everything, the historical behaviour).
    #[serde(default)]
    pub only_claim_own_auctions: bool,

    /// Maximum number of flip items allowed in inventory at once.
    /// Sent to COFL on startup via `/cofl set maxitemsininventory`.
    /// Default: 12.
    #[serde(default = "default_max_items_in_inventory")]
    pub max_items_in_inventory: u64,

    #[serde(default)]
    pub auto_cookie: u64,

    /// Internal: set once the first-run wizard has asked about auto-cookie, so
    /// the prompt does not reappear on every launch. Not a user-facing setting
    /// (edit `auto_cookie` directly to change the threshold afterwards).
    #[serde(default)]
    pub auto_cookie_prompted: bool,

    #[serde(default = "default_true")]
    pub use_cofl_chat: bool,

    #[serde(default = "default_true")]
    pub enable_console_input: bool,

    /// Record the packets `tools/vanilla-oracle` checks to
    /// `logs/packets-<UTC start time>.bin` on every start, restarts included:
    /// configuration phases, container traffic, clicks, keepalives and pings.
    /// Chat is never recorded. It only observes: no packet is changed, delayed
    /// or added. The newest files are kept up to `BAF_PACKET_DUMP_KEEP_MB`
    /// (default 2048) in total, older ones are deleted at start.
    /// `BAF_PACKET_DUMP=<file>` records to that file instead, even when this is
    /// off. Default: false.
    #[serde(default)]
    pub packet_dump: bool,

    // ═══════════════════════════ Proxy ═════════════════════════════
    /// Route the game-adjacent connections through a SOCKS5 proxy: the
    /// Minecraft connection, the Mojang session server and the direct
    /// Mojang/Hypixel HTTP lookups. The flip websocket, Discord webhooks and
    /// the web panel stay direct — they never reveal the game IP and the
    /// proxy would only add latency to flips.
    #[serde(default)]
    pub proxy_enabled: bool,

    /// Proxy server address in `host:port` format, e.g. `"121.124.241.211:3313"`.
    /// Only used when `proxy_enabled = true`. Leave empty to disable.
    #[serde(default, with = "opt_string_as_empty")]
    pub proxy_address: Option<String>,

    /// Proxy credentials in `username:password` format, e.g. `"myuser:mypassword"`.
    /// Leave empty if the proxy requires no authentication.
    #[serde(default, with = "opt_string_as_empty")]
    pub proxy_credentials: Option<String>,

    /// Per-account SOCKS5 proxy overrides, keyed by ingame name. When the
    /// active account (the one this process started for) has an entry here it
    /// REPLACES the global `proxy_*` fields entirely — including `address = ""`,
    /// which deliberately runs that account direct while every other account
    /// keeps using the global proxy. Entries for accounts that are never
    /// started are inert.
    ///
    /// Example:
    /// ```toml
    /// proxy_enabled = true
    /// proxy_address = "82.23.97.65:7791"
    ///
    /// [account_proxies.cxwsi]
    /// address = "51.10.22.33:1080"
    /// credentials = "user:pass"
    ///
    /// [account_proxies.AltAccount]
    /// address = ""   # explicit off: never proxy this one
    /// ```
    /// Takes effect at startup: account switching restarts the process, so the
    /// next account's proxy is picked up on the next launch. The web panel
    /// cannot edit this table yet — edit config.toml by hand.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub account_proxies: HashMap<String, AccountProxy>,

    // ═══════════════════════ Web control panel ═════════════════════════════
    #[serde(default = "default_web_gui_port")]
    pub web_gui_port: u16,

    /// Address the web control panel listens on. `0.0.0.0` (the default) makes
    /// it reachable from other machines, which is what a VPS setup needs. Set
    /// `127.0.0.1` to only allow this machine (reach a VPS through an SSH
    /// tunnel instead: `ssh -L 8080:127.0.0.1:8080 user@vps`).
    #[serde(default = "default_web_gui_bind")]
    pub web_gui_bind: String,

    /// Password required to open the web control panel. A strong random one is
    /// generated the first time this file is written, so a panel is never
    /// reachable without a password. Change it to whatever you like — but it
    /// cannot be left empty: blanking it just generates a fresh random one.
    ///
    /// The panel always serves HTTPS and manages its own certificate, so this
    /// password is never sent over the wire in the clear.
    #[serde(default, with = "opt_string_as_empty")]
    pub web_gui_password: Option<String>,

    /// Path to a PEM certificate (full chain) for the panel, e.g. one issued by
    /// Let's Encrypt. Empty = the bot keeps using the self-signed certificate it
    /// issues itself, which works but makes browsers show a warning.
    ///
    /// Set together with `web_tls_key_path`; setting only one is ignored.
    /// HTTPS is always on either way — these paths only choose WHICH
    /// certificate is presented, they can never turn TLS off.
    #[serde(default, with = "opt_string_as_empty")]
    pub web_tls_cert_path: Option<String>,

    /// Path to the PEM private key matching `web_tls_cert_path`.
    #[serde(default, with = "opt_string_as_empty")]
    pub web_tls_key_path: Option<String>,

    // ═══════════════════════ External API keys ═════════════════════
    /// Hypixel API key for fetching active auctions. Obtain one from https://developer.hypixel.net/
    /// Leave empty to use the Coflnet API as a fallback.
    #[serde(default, with = "opt_string_as_empty")]
    pub hypixel_api_key: Option<String>,

    // ═══════════════════ Discord notifications ═════════════════════
    #[serde(default)]
    /// Discord webhook URL for notifications.
    /// `None` = not yet configured (prompts on next startup).
    /// `Some("")` = explicitly disabled (no further prompts).
    /// `Some(url)` = active webhook.
    pub webhook_url: Option<String>,

    /// Separate Discord webhook URL for bazaar-specific notifications
    /// (order placed, collected, cancelled). Leave empty to use the regular
    /// `webhook_url` for all notifications.
    #[serde(default, with = "opt_string_as_empty")]
    pub bazaar_webhook_url: Option<String>,

    /// Separate Discord webhook URL that receives the finder's flip FEED: every
    /// flip the private finder finds is posted here as a compact embed, bought
    /// or not, so the feed can be watched in its own channel. Strictly opt-in:
    /// leave empty to post nothing (the main `webhook_url` is never flooded
    /// with the raw feed). Buy/sell notifications are unaffected and keep
    /// going to `webhook_url`.
    #[serde(default, with = "opt_string_as_empty")]
    pub finder_flip_webhook_url: Option<String>,

    /// Discord user ID for pinging on legendary/divine flips and bans.
    /// Leave empty to disable pings.
    #[serde(default, with = "opt_string_as_empty")]
    pub discord_id: Option<String>,

    /// Whether to share legendary/divine flip purchases to the public Discord channel.
    /// Defaults to true. Set to false to opt out.
    #[serde(default = "default_true")]
    pub share_legendary_flips: bool,

    /// Ping the owner (via `discord_id`) when another player visits the bot's
    /// island ("[RANK] Name is visiting your island!"). Defaults to true.
    #[serde(default = "default_true")]
    pub notify_island_visitors: bool,

    /// Flip on a FRIEND's island instead of the bot's own. When set to a
    /// friend's IGN the bot goes to their island via `/visit <ign>` (clicking
    /// the "Visit player island" ender-eye at slot 11) wherever it would
    /// otherwise `/is` home, and treats that island as its default location so
    /// the AFK guard doesn't teleport it back. If the friend has guest visits
    /// disabled, the option is ignored for the rest of the session (the bot
    /// flips on its own island) and a webhook is sent. Leave empty to flip on
    /// the bot's own island (the default).
    #[serde(default, with = "opt_string_as_empty")]
    pub visitfriend: Option<String>,

    /// Ping the owner (via `discord_id`) when another player tries to reach the
    /// bot in chat: an incoming whisper/DM, or a guild/party/public line that
    /// directly addresses the bot (name at the start of the message, or
    /// `@name`). A name merely appearing mid-sentence does NOT trigger it.
    /// Defaults to true.
    #[serde(default = "default_true")]
    pub notify_name_mentions: bool,

    // ═══════════════════ Central backend (baf-backend) ═════════════
    /// Stable, per-installation identifier used by the central backend to
    /// recognise this bot across reconnects. Auto-generated on first run and
    /// persisted; do not change it or the backend will treat it as a new bot.
    #[serde(default, with = "opt_string_as_empty")]
    pub instance_id: Option<String>,

    /// Connect to the central backend gateway for remote control + profit
    /// tracking. Defaults to true so every client joins the central server.
    #[serde(default = "default_true")]
    pub backend_enabled: bool,

    /// Central backend gateway WebSocket URL. Defaults to the shared server.
    #[serde(default = "default_backend_url")]
    pub backend_url: String,

    /// Extra Discord user IDs (comma-separated) allowed to control this bot from
    /// Discord, in addition to `discord_id` (the owner). Leave empty for none.
    #[serde(default, with = "opt_string_as_empty")]
    pub backend_allowed_ids: Option<String>,

    // ═══════════════════ Humanization / Rest Breaks ═══════════════
    /// Enable periodic "human-like" rest breaks where the macro disconnects
    /// for a randomized period before reconnecting. Does NOT reset the
    /// account-switching session timer. Default: false.
    #[serde(default)]
    pub humanization_enabled: bool,

    /// Minimum time between rest breaks in minutes. Default: 45.
    #[serde(default = "default_humanization_min_interval_minutes")]
    pub humanization_min_interval_minutes: u64,

    /// Maximum time between rest breaks in minutes. Default: 120.
    #[serde(default = "default_humanization_max_interval_minutes")]
    pub humanization_max_interval_minutes: u64,

    /// Minimum rest break duration in minutes. Default: 2.
    #[serde(default = "default_humanization_min_break_minutes")]
    pub humanization_min_break_minutes: u64,

    /// Maximum rest break duration in minutes. Default: 10.
    #[serde(default = "default_humanization_max_break_minutes")]
    pub humanization_max_break_minutes: u64,

    // ═══════════════════ Stealth session pacing ═══════════════
    /// Randomise how long the account stays ONLINE and OFFLINE so its
    /// join/leave history reads like a person's day instead of a 24/7 macro,
    /// and cap the online time per day so it signs off for the night. When
    /// enabled this takes over the scheduling from the humanization ranges
    /// above (those still drive the panel's on-demand break button).
    /// Default: false.
    #[serde(default)]
    pub stealth_enabled: bool,

    /// Shortest online span before an offline gap, in minutes. Default: 60.
    #[serde(default = "default_stealth_min_session_minutes")]
    pub stealth_min_session_minutes: u64,

    /// Longest online span before an offline gap, in minutes. Default: 300.
    #[serde(default = "default_stealth_max_session_minutes")]
    pub stealth_max_session_minutes: u64,

    /// Shortest offline gap between online spans, in minutes. Default: 30.
    #[serde(default = "default_stealth_min_break_minutes")]
    pub stealth_min_break_minutes: u64,

    /// Longest offline gap between online spans, in minutes. Default: 180.
    #[serde(default = "default_stealth_max_break_minutes")]
    pub stealth_max_break_minutes: u64,

    /// Online time one day is allowed before the macro logs off for the night,
    /// in minutes; the real allowance is redrawn ±9% every day (10-12 h for 660) so no two days
    /// match. 0 = no daily cap, only the spans above apply. Default: 600.
    #[serde(default = "default_stealth_daily_online_minutes")]
    pub stealth_daily_online_minutes: u64,

    // ═══════════════════════ Persisted session state ═══════════════
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub sessions: HashMap<String, CoflSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoflSession {
    pub id: String,
    pub expires: DateTime<Utc>,
}

// Default values
fn default_websocket_url() -> String {
    "wss://sky.coflnet.com/modsocket".to_string()
}

fn default_backend_url() -> String {
    "wss://backend.auctionflipper.bz/ws".to_string()
}

fn default_web_gui_port() -> u16 {
    8080
}

fn default_web_gui_bind() -> String {
    "0.0.0.0".to_string()
}

/// Generate a random panel password.
///
/// The alphabet deliberately drops the characters people mis-transcribe
/// (`0/O`, `1/l/I`) because this password is read off a console banner or out of
/// config.toml and typed by hand. 20 characters of a 58-symbol alphabet is ~117
/// bits, far past anything the 500 ms-per-attempt login endpoint can be walked
/// through.
pub fn generate_web_password() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::rng();
    (0..20)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect()
}

fn default_do_not_relist_ids() -> Vec<String> {
    vec!["HYPERION".to_string(), "TERMINATOR".to_string()]
}

fn default_do_not_relist_finders() -> Vec<String> {
    vec!["craftcost".to_string()]
}

fn default_do_not_relist_over_profit() -> u64 {
    200_000_000
}

/// Canonical form of a finder name for blocklist matching: keep only ASCII
/// alphanumerics, uppercased. So `craftcost`, `CRAFT_COST`, and `CraftCost`
/// all canonicalize to `CRAFTCOST`.
fn canon_finder(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn default_command_delay_ms() -> u64 {
    500
}

fn default_bed_spam_click_delay() -> u64 {
    100
}

fn default_bed_pre_click_ms() -> u64 {
    30
}

fn default_bazaar_order_check_interval_seconds() -> u64 {
    60
}

fn default_bazaar_order_cancel_minutes_per_million() -> u64 {
    1
}

fn default_bazaar_buy_order_max_minutes() -> u64 {
    30
}

fn default_bazaar_sell_relist_minutes() -> u64 {
    30
}

fn default_bazaar_tax_rate() -> f64 {
    1.25
}

fn default_auction_listing_delay_ms() -> u64 {
    1500
}

fn default_auction_duration_hours() -> u64 {
    // 48 h: the 2-day duration fee is ~850 coins more than 24 h, a re-listing
    // after an expiry costs a new 1–2.5% fee.
    48
}

fn default_ah_slot_swap_flip_profit() -> u64 {
    5_000_000
}

fn default_new_item_max_age_days() -> u64 {
    30
}

fn default_new_item_lbin_undercut_percent() -> f64 {
    5.0
}

fn default_bz_min_margin() -> f64 {
    2.0
}
fn default_bz_max_margin() -> f64 {
    40.0
}
fn default_bz_min_turnover() -> u64 {
    20_000_000
}
fn default_bz_max_spike() -> f64 {
    10.0
}
fn default_bz_volume_share() -> f64 {
    5.0
}
fn default_bz_max_order_value() -> u64 {
    15_000_000
}
fn default_bz_min_order_profit() -> u64 {
    250_000
}
fn default_bz_own_picks() -> String {
    "log".to_string()
}
fn frikadellen_default_bz_skip_items() -> Vec<String> {
    crate::bazaar_gates::default_skip_items()
}

fn default_bazaar_max_inventory_stacks() -> usize {
    6
}

fn default_startup_cleanup_huge_flip_profit() -> u64 {
    // 0 = AH flips are never held for the login cleanup (holding them loses
    // flips; the cleanup's clicks give way to buys anyway).
    0
}

fn default_max_items_in_inventory() -> u64 {
    12
}

fn default_true() -> bool {
    true
}

fn default_humanization_min_interval_minutes() -> u64 {
    45
}

fn default_humanization_max_interval_minutes() -> u64 {
    120
}

fn default_humanization_min_break_minutes() -> u64 {
    2
}

fn default_humanization_max_break_minutes() -> u64 {
    10
}

fn default_stealth_min_session_minutes() -> u64 {
    60
}

fn default_stealth_max_session_minutes() -> u64 {
    300
}

fn default_stealth_min_break_minutes() -> u64 {
    30
}

fn default_stealth_max_break_minutes() -> u64 {
    180
}

fn default_stealth_daily_online_minutes() -> u64 {
    600
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // Account
            ingame_name: None,
            multi_switch_time: None,
            // Coflnet connection
            websocket_url: default_websocket_url(),
            multisocket_urls: Vec::new(),
            // Private finder
            finder_ws_url: None,
            finder_ws_token: None,
            finder_report_purse: false,
            finder_auto_list: true,
            // Auto-relist blocklist
            do_not_relist_ids: default_do_not_relist_ids(),
            do_not_relist_finders: default_do_not_relist_finders(),
            do_not_relist_over_profit: default_do_not_relist_over_profit(),
            // Flip behaviour toggles
            enable_bazaar_flips: true,
            enable_ah_flips: true,
            remove_drill_parts: false,
            skip: false,
            bed_skip: false,
            bedtiming: true,
            // Timing / delays
            command_delay_ms: default_command_delay_ms(),
            bed_spam_click_delay: default_bed_spam_click_delay(),
            bed_pre_click_ms: default_bed_pre_click_ms(),
            auction_listing_delay_ms: default_auction_listing_delay_ms(),
            // Bazaar settings
            bazaar_order_check_interval_seconds: default_bazaar_order_check_interval_seconds(),
            bazaar_order_cancel_minutes_per_million:
                default_bazaar_order_cancel_minutes_per_million(),
            bazaar_buy_order_max_minutes: default_bazaar_buy_order_max_minutes(),
            bazaar_sell_relist_minutes: default_bazaar_sell_relist_minutes(),
            bazaar_tax_rate: default_bazaar_tax_rate(),
            // Auction / inventory / runtime
            auction_duration_hours: default_auction_duration_hours(),
            new_item_lbin_relist: true,
            new_item_max_age_days: default_new_item_max_age_days(),
            new_item_lbin_undercut_percent: default_new_item_lbin_undercut_percent(),
            comparable_lbin_pricing: true,
            sold_median_pricing: true,
            ah_slot_swap_flip_profit: default_ah_slot_swap_flip_profit(),
            startup_bazaar_cleanup: true,
            startup_cleanup_huge_flip_profit: default_startup_cleanup_huge_flip_profit(),
            bazaar_instasell_leftovers: false,
            bazaar_max_inventory_stacks: default_bazaar_max_inventory_stacks(),
            bazaar_buy_min_margin_percent: default_bz_min_margin(),
            bazaar_buy_max_margin_percent: default_bz_max_margin(),
            bazaar_buy_min_turnover_per_hour: default_bz_min_turnover(),
            bazaar_buy_max_spike_percent: default_bz_max_spike(),
            bazaar_buy_volume_share_percent: default_bz_volume_share(),
            bazaar_buy_max_order_value: default_bz_max_order_value(),
            bazaar_buy_skip_items: frikadellen_default_bz_skip_items(),
            bazaar_sell_at_market_items: Vec::new(),
            bazaar_never_sell_items: Vec::new(),
            bazaar_min_order_profit: default_bz_min_order_profit(),
            bazaar_own_picks: default_bz_own_picks(),
            only_claim_own_auctions: false,
            max_items_in_inventory: default_max_items_in_inventory(),
            auto_cookie: 0,
            auto_cookie_prompted: false,
            use_cofl_chat: true,
            enable_console_input: true,
            packet_dump: false,
            // Proxy
            proxy_enabled: false,
            proxy_address: None,
            proxy_credentials: None,
            account_proxies: HashMap::new(),
            // Web control panel
            web_gui_port: default_web_gui_port(),
            web_gui_bind: default_web_gui_bind(),
            web_gui_password: None,
            web_tls_cert_path: None,
            web_tls_key_path: None,
            // External API keys
            hypixel_api_key: None,
            // Discord notifications
            webhook_url: None,
            bazaar_webhook_url: None,
            finder_flip_webhook_url: None,
            discord_id: None,
            share_legendary_flips: true,
            notify_island_visitors: true,
            visitfriend: None,
            notify_name_mentions: true,
            // Central backend
            instance_id: None,
            backend_enabled: true,
            backend_url: default_backend_url(),
            backend_allowed_ids: None,
            // Humanization / rest breaks
            humanization_enabled: false,
            humanization_min_interval_minutes: default_humanization_min_interval_minutes(),
            humanization_max_interval_minutes: default_humanization_max_interval_minutes(),
            humanization_min_break_minutes: default_humanization_min_break_minutes(),
            humanization_max_break_minutes: default_humanization_max_break_minutes(),
            // Stealth session pacing
            stealth_enabled: false,
            stealth_min_session_minutes: default_stealth_min_session_minutes(),
            stealth_max_session_minutes: default_stealth_max_session_minutes(),
            stealth_min_break_minutes: default_stealth_min_break_minutes(),
            stealth_max_break_minutes: default_stealth_max_break_minutes(),
            stealth_daily_online_minutes: default_stealth_daily_online_minutes(),
            // Persisted session state
            sessions: HashMap::new(),
        }
    }
}

impl Config {
    /// Guarantee the control panel has a password, generating one if it does not.
    ///
    /// Returns the password when it had to invent one, so the caller can shout
    /// about it — a password nobody is told about is the same as a lockout.
    ///
    /// This runs on every load, not just on first write, because the panel
    /// exposes full bot control (chat, config, account switching) and an
    /// unauthenticated one on a public VPS is exactly how instances get taken
    /// over. Blanking the field is therefore not a way to disable auth.
    pub fn ensure_web_gui_password(&mut self) -> Option<String> {
        if self
            .web_gui_password
            .as_deref()
            .is_some_and(|p| !p.is_empty())
        {
            return None;
        }
        let generated = generate_web_password();
        self.web_gui_password = Some(generated.clone());
        Some(generated)
    }

    /// Reset a Coflnet `websocket_url` that got pinned to a regional host back
    /// to the neutral entry point, returning the URL that was cleared.
    ///
    /// COFL sends every user to their nearest modsocket itself, so
    /// `sky.coflnet.com` is the correct value in every region and a regional
    /// host in the config is never something the user needs. Older builds
    /// persisted COFL's redirect target here, which pinned the account to one
    /// region for good — including regional hosts that later stopped resolving,
    /// leaving the bot unable to connect at all.
    ///
    /// Only the primary socket is healed. `multisocket_urls` is where regional
    /// hosts are a deliberate choice, and non-Coflnet URLs are the private
    /// finder, so both are left exactly as the user set them.
    pub fn reset_regional_websocket_url(&mut self) -> Option<String> {
        let url = self.websocket_url.trim();
        if url.is_empty() || !crate::websocket::client::is_cofl_url(url) {
            return None;
        }
        let host = url
            .strip_prefix("wss://")
            .or_else(|| url.strip_prefix("ws://"))
            .unwrap_or(url);
        if host
            .split('/')
            .next()
            .is_some_and(|h| h == "sky.coflnet.com")
        {
            return None;
        }
        let previous = self.websocket_url.clone();
        self.websocket_url = default_websocket_url();
        Some(previous)
    }

    /// Normalize the finder relist blocklist before it is persisted so the
    /// generated config stays easy to read and comparisons are reliable.
    pub fn normalize_do_not_relist_ids(&mut self) {
        self.do_not_relist_ids = self
            .do_not_relist_ids
            .iter()
            .map(|id| id.trim().to_ascii_uppercase())
            .filter(|id| !id.is_empty())
            .collect();
        self.do_not_relist_ids.sort();
        self.do_not_relist_ids.dedup();

        // Finders: keep the user's spelling but drop blanks/dupes (matching is
        // punctuation/case-insensitive via canon_finder, so we don't rewrite).
        self.do_not_relist_finders = self
            .do_not_relist_finders
            .iter()
            .map(|f| f.trim().to_string())
            .filter(|f| !canon_finder(f).is_empty())
            .collect();
        self.do_not_relist_finders
            .dedup_by(|a, b| canon_finder(a) == canon_finder(b));
    }

    /// True when this SkyBlock item ID is excluded from automatic finder
    /// relisting. Input is intentionally normalized here too, so callers do
    /// not depend on where the id came from (NBT, JSON, or UI).
    pub fn should_not_relist_id(&self, item_id: &str) -> bool {
        self.do_not_relist_ids
            .binary_search(&item_id.trim().to_ascii_uppercase())
            .is_ok()
    }

    /// True when a flip found by `finder` must not be auto-relisted. Matching
    /// is punctuation/case-insensitive (`craftcost` == `CRAFT_COST`).
    pub fn should_not_relist_finder(&self, finder: &str) -> bool {
        let target = canon_finder(finder);
        !target.is_empty()
            && self
                .do_not_relist_finders
                .iter()
                .any(|f| canon_finder(f) == target)
    }

    /// True when a flip's expected profit (coins) is at or above the relist
    /// ceiling. A ceiling of 0 disables the check.
    pub fn should_not_relist_profit(&self, profit: i64) -> bool {
        self.do_not_relist_over_profit > 0 && profit >= self.do_not_relist_over_profit as i64
    }

    /// Central relist blocklist gate for both COFL and finder flips. Returns
    /// `Some(reason)` (for the chat/log line) when the item must be held rather
    /// than auto-relisted, or `None` when it may be listed. Each argument is
    /// optional so callers pass whatever they know at the relist site.
    pub fn relist_block_reason(
        &self,
        item_id: Option<&str>,
        finder: Option<&str>,
        profit: Option<i64>,
    ) -> Option<String> {
        if let Some(id) = item_id {
            if !id.is_empty() && self.should_not_relist_id(id) {
                return Some(format!(
                    "item id {} is in do_not_relist_ids",
                    id.trim().to_ascii_uppercase()
                ));
            }
        }
        if let Some(f) = finder {
            if self.should_not_relist_finder(f) {
                return Some(format!("finder {} is in do_not_relist_finders", f));
            }
        }
        if let Some(p) = profit {
            if self.should_not_relist_profit(p) {
                return Some(format!(
                    "profit {} ≥ do_not_relist_over_profit {}",
                    p, self.do_not_relist_over_profit
                ));
            }
        }
        None
    }

    pub fn bedtiming_enabled(&self) -> bool {
        self.bedtiming
    }

    pub fn skip_enabled(&self) -> bool {
        self.skip
    }

    pub fn bed_skip_enabled(&self) -> bool {
        self.bed_skip
    }

    /// Returns the webhook URL only if it is non-empty.
    pub fn active_webhook_url(&self) -> Option<&str> {
        self.webhook_url.as_deref().filter(|u| !u.is_empty())
    }

    /// Returns the bazaar-specific webhook URL if set, otherwise falls back
    /// to the regular `webhook_url`. Returns `None` if neither is configured.
    pub fn active_bazaar_webhook_url(&self) -> Option<&str> {
        self.bazaar_webhook_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .or_else(|| self.active_webhook_url())
    }

    /// Returns the finder flip-feed webhook URL only if it is non-empty. Unlike
    /// the bazaar webhook this does NOT fall back to `webhook_url`: the raw
    /// found-flip feed must never flood the personal notification webhook.
    pub fn active_finder_flip_webhook_url(&self) -> Option<&str> {
        self.finder_flip_webhook_url
            .as_deref()
            .filter(|u| !u.is_empty())
    }

    /// Returns the Discord user ID only if it is non-empty.
    pub fn active_discord_id(&self) -> Option<&str> {
        self.discord_id.as_deref().filter(|id| !id.is_empty())
    }

    /// Parse `backend_allowed_ids` (comma-separated) into a list of Discord IDs.
    pub fn backend_allowed_ids_list(&self) -> Vec<String> {
        match &self.backend_allowed_ids {
            None => vec![],
            Some(s) => s
                .split(',')
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty())
                .collect(),
        }
    }

    /// Returns all ingame names parsed from the (comma-separated) `ingame_name` field.
    /// `"Account1,Account2"` → `["Account1", "Account2"]`
    pub fn ingame_names(&self) -> Vec<String> {
        match &self.ingame_name {
            None => vec![],
            Some(s) => s
                .split(',')
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .collect(),
        }
    }

    /// Returns the proxy username parsed from `proxy_credentials` (`"user:pass"` → `"user"`).
    pub fn proxy_username(&self) -> Option<&str> {
        let creds = self.proxy_credentials.as_deref()?;
        // splitn(2, ':').next() always returns Some for non-empty iterators
        Some(creds.split(':').next().unwrap())
    }

    /// Returns the proxy password parsed from `proxy_credentials` (`"user:pass"` → `"pass"`).
    pub fn proxy_password(&self) -> Option<&str> {
        let creds = self.proxy_credentials.as_deref()?;
        let colon_pos = creds.find(':')?;
        Some(&creds[colon_pos + 1..])
    }
}

#[cfg(test)]
mod tests {
    use super::{default_web_gui_port, generate_web_password, Config};

    #[test]
    fn default_config_enables_bedtiming() {
        let config = Config::default();
        assert!(config.bedtiming_enabled());
    }

    #[test]
    fn default_websocket_is_the_neutral_coflnet_entry_point() {
        // Not a regional host: COFL redirects each user to their nearest
        // modsocket, so this one value is correct everywhere.
        assert_eq!(
            Config::default().websocket_url,
            "wss://sky.coflnet.com/modsocket"
        );
        assert!(Config::default().reset_regional_websocket_url().is_none());
    }

    #[test]
    fn a_pinned_regional_socket_is_reset_to_the_default() {
        let mut config = Config {
            websocket_url: "wss://us-sky.coflnet.com/modsocket".to_string(),
            ..Config::default()
        };
        assert_eq!(
            config.reset_regional_websocket_url().as_deref(),
            Some("wss://us-sky.coflnet.com/modsocket")
        );
        assert_eq!(config.websocket_url, "wss://sky.coflnet.com/modsocket");
    }

    #[test]
    fn a_finder_socket_is_never_reset() {
        // The private finder is not Coflnet and must survive the heal untouched.
        let mut config = Config {
            websocket_url: "ws://127.0.0.1:15101".to_string(),
            ..Config::default()
        };
        assert!(config.reset_regional_websocket_url().is_none());
        assert_eq!(config.websocket_url, "ws://127.0.0.1:15101");
    }

    #[test]
    fn extra_regional_sockets_are_left_alone() {
        // Regional hosts in multisocket_urls are a deliberate choice.
        let mut config = Config {
            multisocket_urls: vec!["wss://us-sky.coflnet.com/modsocket".to_string()],
            ..Config::default()
        };
        assert!(config.reset_regional_websocket_url().is_none());
        assert_eq!(
            config.multisocket_urls,
            vec!["wss://us-sky.coflnet.com/modsocket"]
        );
    }

    #[test]
    fn default_config_includes_bedtiming() {
        let toml =
            toml::to_string_pretty(&Config::default()).expect("default config should serialize");
        assert!(
            toml.contains("bedtiming = true"),
            "bedtiming should appear in default config"
        );
    }

    #[test]
    fn manual_bedtiming_false_disables_flag() {
        let config: Config = toml::from_str("bedtiming = false").expect("config should parse");
        assert!(!config.bedtiming_enabled());
    }

    #[test]
    fn legacy_freemoney_alias_still_works() {
        // Old configs using `freemoney = true` must keep enabling bed timing.
        let config: Config = toml::from_str("freemoney = true").expect("config should parse");
        assert!(config.bedtiming_enabled());
        let config: Config = toml::from_str("freemoney = false").expect("config should parse");
        assert!(!config.bedtiming_enabled());
    }

    #[test]
    fn bedtiming_defaults_true_when_absent() {
        let config: Config = toml::from_str("").expect("config should parse");
        assert!(config.bedtiming_enabled());
    }

    #[test]
    fn parses_bed_spam_click_delay() {
        let config: Config =
            toml::from_str("bed_spam_click_delay = 125").expect("config should parse");
        assert_eq!(config.bed_spam_click_delay, 125);
    }

    #[test]
    fn default_bed_pre_click_ms() {
        let config = Config::default();
        assert_eq!(config.bed_pre_click_ms, 30);
    }

    #[test]
    fn parses_bed_pre_click_ms() {
        let config: Config = toml::from_str("bed_pre_click_ms = 300").expect("config should parse");
        assert_eq!(config.bed_pre_click_ms, 300);
    }

    #[test]
    fn single_ingame_name() {
        let config: Config =
            toml::from_str(r#"ingame_name = "Player1""#).expect("config should parse");
        assert_eq!(config.ingame_names(), vec!["Player1"]);
    }

    #[test]
    fn multiple_ingame_names() {
        let config: Config = toml::from_str(r#"ingame_name = "Player1,Player2,Player3""#)
            .expect("config should parse");
        assert_eq!(config.ingame_names(), vec!["Player1", "Player2", "Player3"]);
    }

    #[test]
    fn multiple_ingame_names_with_spaces() {
        let config: Config = toml::from_str(r#"ingame_name = "Player1, Player2 , Player3""#)
            .expect("config should parse");
        assert_eq!(config.ingame_names(), vec!["Player1", "Player2", "Player3"]);
    }

    #[test]
    fn no_ingame_name() {
        let config = Config::default();
        assert!(config.ingame_names().is_empty());
    }

    #[test]
    fn parses_multi_switch_time() {
        let config: Config =
            toml::from_str("multi_switch_time = 12.0").expect("config should parse");
        assert_eq!(config.multi_switch_time, Some(12.0));
    }

    #[test]
    fn multi_switch_time_zero_is_none() {
        let config: Config =
            toml::from_str("multi_switch_time = 0.0").expect("config should parse");
        assert_eq!(config.multi_switch_time, None);
    }

    #[test]
    fn multi_switch_time_default_serializes_as_zero() {
        let toml =
            toml::to_string_pretty(&Config::default()).expect("default config should serialize");
        assert!(toml.contains("multi_switch_time = 0.0"));
    }

    #[test]
    fn proxy_credentials_parsing() {
        let config: Config = toml::from_str(r#"proxy_credentials = "myuser:mypassword""#)
            .expect("config should parse");
        assert_eq!(config.proxy_username(), Some("myuser"));
        assert_eq!(config.proxy_password(), Some("mypassword"));
    }

    #[test]
    fn proxy_credentials_password_with_colon() {
        let config: Config =
            toml::from_str(r#"proxy_credentials = "user:pass:word""#).expect("config should parse");
        assert_eq!(config.proxy_username(), Some("user"));
        assert_eq!(config.proxy_password(), Some("pass:word"));
    }

    #[test]
    fn proxy_empty_string_is_none() {
        let config: Config = toml::from_str(r#"proxy_address = """#).expect("config should parse");
        assert_eq!(config.proxy_address, None);
    }

    #[test]
    fn account_proxies_parse_and_split_credentials() {
        let config: Config = toml::from_str(
            r#"
            [account_proxies.cxwsi]
            address = "51.10.22.33:1080"
            credentials = "user:pass"

            [account_proxies.AltAccount]
            address = ""
        "#,
        )
        .expect("config should parse");
        assert_eq!(config.account_proxies.len(), 2);
        let main = config.account_proxies.get("cxwsi").expect("entry exists");
        assert_eq!(main.address.as_deref(), Some("51.10.22.33:1080"));
        assert_eq!(main.username().as_deref(), Some("user"));
        assert_eq!(main.password().as_deref(), Some("pass"));
        let alt = config
            .account_proxies
            .get("AltAccount")
            .expect("entry exists");
        assert_eq!(alt.address, None, "empty address deserializes to None");
        assert_eq!(alt.credentials, None);
    }

    #[test]
    fn account_proxies_absent_by_default_and_skipped_when_empty() {
        let config: Config = toml::from_str(r#"ingame_name = "Player1""#).expect("parses");
        assert!(config.account_proxies.is_empty());
        // Round-trip: an untouched map must not add noise to saved configs.
        let serialized = toml::to_string(&config).expect("serializes");
        assert!(
            !serialized.contains("account_proxies"),
            "empty account_proxies should be skipped, got: {serialized}"
        );
    }

    #[test]
    fn account_proxy_credentials_with_colon_in_password() {
        let config: Config = toml::from_str(
            r#"
            [account_proxies.Player1]
            address = "1.2.3.4:7791"
            credentials = "user:pass:word"
        "#,
        )
        .expect("parses");
        let ap = config.account_proxies.get("Player1").unwrap();
        assert_eq!(ap.username().as_deref(), Some("user"));
        assert_eq!(ap.password().as_deref(), Some("pass:word"));
    }

    #[test]
    fn web_gui_password_empty_string_is_none() {
        let config: Config =
            toml::from_str(r#"web_gui_password = """#).expect("config should parse");
        assert_eq!(config.web_gui_password, None);
    }

    #[test]
    fn ensure_web_gui_password_fills_in_a_missing_one() {
        let mut config: Config =
            toml::from_str(r#"web_gui_password = """#).expect("config should parse");
        let generated = config
            .ensure_web_gui_password()
            .expect("should generate one");
        assert_eq!(config.web_gui_password.as_deref(), Some(generated.as_str()));
        assert_eq!(generated.len(), 20);
        assert!(generated.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn ensure_web_gui_password_keeps_a_configured_one() {
        let mut config: Config =
            toml::from_str(r#"web_gui_password = "hunter2""#).expect("config should parse");
        assert_eq!(config.ensure_web_gui_password(), None);
        assert_eq!(config.web_gui_password.as_deref(), Some("hunter2"));
    }

    #[test]
    fn generated_web_passwords_differ() {
        // A constant "random" default would be worse than none at all: every
        // install would ship the same publicly known password.
        assert_ne!(generate_web_password(), generate_web_password());
    }

    #[test]
    fn generated_web_passwords_avoid_ambiguous_characters() {
        let pw = generate_web_password();
        for c in ['0', 'O', '1', 'l', 'I'] {
            assert!(!pw.contains(c), "{pw} contains hand-transcription trap {c}");
        }
    }

    #[test]
    fn removed_web_https_flag_does_not_break_existing_configs() {
        // `web_https` really is gone (TLS is unconditional), so configs written
        // by older builds must still parse rather than refusing to start...
        let config: Config = toml::from_str(
            "web_https = true\nweb_tls_cert_path = \"/etc/cert.pem\"\nweb_tls_key_path = \"/etc/key.pem\"",
        )
        .expect("the stale web_https key should be ignored, not fatal");
        assert_eq!(config.web_gui_port, default_web_gui_port());

        // ...but the certificate PATHS are real settings again. Dropping them
        // silently discarded the certificate people had installed and left the
        // panel on its self-signed one.
        assert_eq!(config.web_tls_cert_path.as_deref(), Some("/etc/cert.pem"));
        assert_eq!(config.web_tls_key_path.as_deref(), Some("/etc/key.pem"));
    }

    #[test]
    fn web_gui_bind_defaults_to_all_interfaces_and_can_be_restricted() {
        // Old configs have no web_gui_bind and must keep listening everywhere,
        // otherwise VPS users would suddenly lose their panel.
        let config: Config = toml::from_str("").expect("empty config should parse");
        assert_eq!(config.web_gui_bind, "0.0.0.0");

        let config: Config =
            toml::from_str(r#"web_gui_bind = "127.0.0.1""#).expect("config should parse");
        assert_eq!(config.web_gui_bind, "127.0.0.1");
    }

    #[test]
    fn tls_paths_survive_a_config_round_trip() {
        // The loader re-saves on every load, so a field that serializes wrong is
        // a field the user loses on the next start.
        let config = Config {
            web_tls_cert_path: Some("/etc/le/fullchain.pem".to_string()),
            web_tls_key_path: Some("/etc/le/privkey.pem".to_string()),
            ..Config::default()
        };
        let toml = toml::to_string_pretty(&config).expect("serializes");
        let parsed: Config = toml::from_str(&toml).expect("parses back");
        assert_eq!(
            parsed.web_tls_cert_path.as_deref(),
            Some("/etc/le/fullchain.pem")
        );
        assert_eq!(
            parsed.web_tls_key_path.as_deref(),
            Some("/etc/le/privkey.pem")
        );
    }

    #[test]
    fn optional_fields_appear_in_default_config() {
        let toml =
            toml::to_string_pretty(&Config::default()).expect("default config should serialize");
        assert!(
            toml.contains("web_gui_password"),
            "web_gui_password should appear in default config"
        );
        assert!(
            toml.contains("proxy_address"),
            "proxy_address should appear in default config"
        );
        assert!(
            toml.contains("proxy_credentials"),
            "proxy_credentials should appear in default config"
        );
        assert!(
            toml.contains("multi_switch_time"),
            "multi_switch_time should appear in default config"
        );
        assert!(
            toml.contains("discord_id"),
            "discord_id should appear in default config"
        );
        assert!(
            toml.contains("do_not_relist_ids"),
            "do_not_relist_ids should appear in default config"
        );
        assert!(
            toml.contains("do_not_relist_finders"),
            "do_not_relist_finders should appear in default config"
        );
        assert!(
            toml.contains("do_not_relist_over_profit"),
            "do_not_relist_over_profit should appear in default config"
        );
    }

    #[test]
    fn relist_blocklist_defaults() {
        let c = Config::default();
        assert_eq!(c.do_not_relist_ids, vec!["HYPERION", "TERMINATOR"]);
        assert_eq!(c.do_not_relist_finders, vec!["craftcost"]);
        assert_eq!(c.do_not_relist_over_profit, 200_000_000);
    }

    #[test]
    fn relist_block_reason_covers_all_three_axes() {
        let c = Config::default();
        // Item id (case-insensitive)
        assert!(c
            .relist_block_reason(Some("hyperion"), None, None)
            .is_some());
        assert!(c
            .relist_block_reason(Some("ASPECT_OF_THE_END"), None, None)
            .is_none());
        // Finder (punctuation/case-insensitive)
        assert!(c
            .relist_block_reason(None, Some("CRAFT_COST"), None)
            .is_some());
        assert!(c
            .relist_block_reason(None, Some("CraftCost"), None)
            .is_some());
        assert!(c.relist_block_reason(None, Some("SNIPER"), None).is_none());
        // Profit ceiling (>= 200m held; below still lists)
        assert!(c
            .relist_block_reason(None, None, Some(200_000_000))
            .is_some());
        assert!(c
            .relist_block_reason(None, None, Some(250_000_000))
            .is_some());
        assert!(c
            .relist_block_reason(None, None, Some(199_999_999))
            .is_none());
        // Nothing supplied → never blocks.
        assert!(c.relist_block_reason(None, None, None).is_none());
    }

    #[test]
    fn relist_over_profit_zero_disables() {
        let c: Config = toml::from_str("do_not_relist_over_profit = 0").expect("parse");
        assert!(
            !c.should_not_relist_profit(i64::MAX),
            "0 disables the profit gate"
        );
    }

    #[test]
    fn do_not_relist_ids_are_normalized_sorted_and_matched() {
        let mut config: Config = toml::from_str(
            "do_not_relist_ids = [\" juju_shortbow \", \"HYPERION\", \"JUJU_SHORTBOW\", \"\"]",
        )
        .expect("config should parse");
        config.normalize_do_not_relist_ids();
        assert_eq!(config.do_not_relist_ids, vec!["HYPERION", "JUJU_SHORTBOW"]);
        assert!(config.should_not_relist_id("juju_shortbow"));
        assert!(config.should_not_relist_id(" JUJU_SHORTBOW "));
        assert!(!config.should_not_relist_id("TERMINATOR"));
    }

    #[test]
    fn proxy_fields_use_new_names() {
        let config: Config = toml::from_str(
            r#"
proxy_enabled = true
proxy_address = "121.124.241.211:3313"
proxy_credentials = "myuser:mypassword"
"#,
        )
        .expect("config should parse");
        assert!(config.proxy_enabled);
        assert_eq!(
            config.proxy_address.as_deref(),
            Some("121.124.241.211:3313")
        );
        assert_eq!(config.proxy_username(), Some("myuser"));
        assert_eq!(config.proxy_password(), Some("mypassword"));
    }

    #[test]
    fn default_config_has_no_skip_field() {
        let toml =
            toml::to_string_pretty(&Config::default()).expect("default config should serialize");
        assert!(!toml.contains("[skip]"));
        assert!(!toml.contains("min_profit"));
    }

    #[test]
    fn discord_id_empty_string_is_none() {
        let config: Config = toml::from_str(r#"discord_id = """#).expect("config should parse");
        assert_eq!(config.discord_id, None);
        assert_eq!(config.active_discord_id(), None);
    }

    #[test]
    fn discord_id_parses_and_returns_active() {
        let config: Config =
            toml::from_str(r#"discord_id = "123456789012345678""#).expect("config should parse");
        assert_eq!(config.active_discord_id(), Some("123456789012345678"));
    }

    #[test]
    fn skip_defaults_to_false() {
        let config = Config::default();
        assert!(!config.skip_enabled());
    }

    #[test]
    fn parses_skip_true() {
        let config: Config = toml::from_str("skip = true").expect("config should parse");
        assert!(config.skip_enabled());
    }

    #[test]
    fn parses_skip_false() {
        let config: Config = toml::from_str("skip = false").expect("config should parse");
        assert!(!config.skip_enabled());
    }

    #[test]
    fn fastbuy_alias_still_works() {
        let config: Config = toml::from_str("fastbuy = true").expect("config should parse");
        assert!(config.skip_enabled());
    }

    #[test]
    fn skip_appears_in_default_config() {
        let toml =
            toml::to_string_pretty(&Config::default()).expect("default config should serialize");
        assert!(
            toml.lines().any(|l| l.trim() == "skip = false"),
            "skip should appear in default config"
        );
    }

    #[test]
    fn bed_skip_defaults_to_false() {
        let config = Config::default();
        assert!(!config.bed_skip_enabled());
        let config: Config = toml::from_str("skip = true").expect("config should parse");
        assert!(
            !config.bed_skip_enabled(),
            "skip alone must not turn on bed skip"
        );
    }

    #[test]
    fn parses_bed_skip() {
        let config: Config = toml::from_str("bed_skip = true").expect("config should parse");
        assert!(config.bed_skip_enabled());
        assert!(
            !config.skip_enabled(),
            "bed_skip alone must not turn on skip"
        );
        let config: Config = toml::from_str("bed_skip = false").expect("config should parse");
        assert!(!config.bed_skip_enabled());
    }

    #[test]
    fn bedskip_alias_works() {
        let config: Config = toml::from_str("bedskip = true").expect("config should parse");
        assert!(config.bed_skip_enabled());
    }

    #[test]
    fn bed_skip_appears_in_default_config() {
        let toml =
            toml::to_string_pretty(&Config::default()).expect("default config should serialize");
        assert!(
            toml.lines().any(|l| l.trim() == "bed_skip = false"),
            "bed_skip should appear in default config"
        );
    }

    #[test]
    fn bazaar_pick_and_profit_keys_have_defaults() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.bazaar_min_order_profit, 250_000);
        assert_eq!(config.bazaar_own_picks, "log");
        let config: Config =
            toml::from_str("bazaar_min_order_profit = 0\nbazaar_own_picks = \"off\"").unwrap();
        assert_eq!(config.bazaar_min_order_profit, 0);
        assert_eq!(config.bazaar_own_picks, "off");
    }

    #[test]
    fn bazaar_webhook_url_defaults_to_none() {
        let config: Config = toml::from_str("").expect("config should parse");
        assert_eq!(config.bazaar_webhook_url, None);
        assert_eq!(config.active_bazaar_webhook_url(), None);
    }

    #[test]
    fn bazaar_webhook_url_falls_back_to_regular() {
        let config: Config =
            toml::from_str(r#"webhook_url = "https://discord.com/api/webhooks/main""#)
                .expect("config should parse");
        assert_eq!(
            config.active_bazaar_webhook_url(),
            Some("https://discord.com/api/webhooks/main")
        );
    }

    #[test]
    fn bazaar_webhook_url_overrides_regular() {
        let config: Config = toml::from_str(
            r#"webhook_url = "https://discord.com/api/webhooks/main"
bazaar_webhook_url = "https://discord.com/api/webhooks/bazaar""#,
        )
        .expect("config should parse");
        assert_eq!(
            config.active_bazaar_webhook_url(),
            Some("https://discord.com/api/webhooks/bazaar")
        );
        // Regular webhook is unchanged
        assert_eq!(
            config.active_webhook_url(),
            Some("https://discord.com/api/webhooks/main")
        );
    }

    #[test]
    fn bazaar_webhook_url_empty_string_falls_back() {
        let config: Config = toml::from_str(
            r#"webhook_url = "https://discord.com/api/webhooks/main"
bazaar_webhook_url = """#,
        )
        .expect("config should parse");
        assert_eq!(
            config.active_bazaar_webhook_url(),
            Some("https://discord.com/api/webhooks/main")
        );
    }

    #[test]
    fn finder_flip_webhook_url_defaults_to_none() {
        let config: Config = toml::from_str("").expect("config should parse");
        assert_eq!(config.finder_flip_webhook_url, None);
        assert_eq!(config.active_finder_flip_webhook_url(), None);
    }

    #[test]
    fn finder_flip_webhook_url_is_strictly_opt_in() {
        // The raw found-flip feed must never fall back to the personal
        // webhook: unset (or empty) means the feed is simply not posted.
        let config: Config =
            toml::from_str(r#"webhook_url = "https://discord.com/api/webhooks/main""#)
                .expect("config should parse");
        assert_eq!(config.active_finder_flip_webhook_url(), None);
        let config: Config = toml::from_str(
            r#"webhook_url = "https://discord.com/api/webhooks/main"
finder_flip_webhook_url = """#,
        )
        .expect("config should parse");
        assert_eq!(config.active_finder_flip_webhook_url(), None);
    }

    #[test]
    fn finder_flip_webhook_url_set_is_active() {
        let config: Config = toml::from_str(
            r#"webhook_url = "https://discord.com/api/webhooks/main"
finder_flip_webhook_url = "https://discord.com/api/webhooks/finder""#,
        )
        .expect("config should parse");
        assert_eq!(
            config.active_finder_flip_webhook_url(),
            Some("https://discord.com/api/webhooks/finder")
        );
        // Regular webhook is unchanged
        assert_eq!(
            config.active_webhook_url(),
            Some("https://discord.com/api/webhooks/main")
        );
    }
}

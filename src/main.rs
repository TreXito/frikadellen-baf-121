use anyhow::Result;
use dialoguer::{Confirm, Input};
use frikadellen_baf::utils::restart_process;
use frikadellen_baf::{
    bot::BotClient,
    config::ConfigLoader,
    logging::{init_logger, print_mc_chat},
    state::CommandQueue,
    types::Flip,
    web::WebSharedState,
    websocket::CoflWebSocket,
};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicI64, Ordering},
    Arc, Mutex,
};
use std::time::Instant;
use tokio::sync::broadcast;
use tokio::time::{sleep, Duration};
use tracing::{debug, error, info, warn};

mod app;
use app::*;

const VERSION: &str = "af-3.0";
/// At most one AH slot swap per this many seconds (src/ah_slot_swap.rs).
const AH_SLOT_SWAP_COOLDOWN_SECS: u64 = 5 * 60;
/// How long a received flip is kept for the "You purchased" line.
const FLIP_OFFER_KEEP: Duration = Duration::from_secs(600);
/// How often the claim task checks for a claim signal (src/ah_claims.rs).
/// The check itself opens nothing; the blind sweep is ~45 min.
const PERIODIC_AH_CLAIM_CHECK_INTERVAL_SECS: u64 = 60;
/// If no auction has been listed for this many seconds, force a `/cofl sellinventory`
/// plus claim sold/purchased auctions to unblock stuck inventory.
const INVENTORY_IDLE_SELLINVENTORY_SECS: u64 = 30 * 60; // 30 minutes
const GITHUB_REPO: &str = "TreXito/frikadellen-baf-121";

/// Base delay per consecutive rejoin attempt (seconds).
const REJOIN_BACKOFF_BASE_SECS: u64 = 60;
/// Maximum backoff delay between rejoin attempts (seconds).
const REJOIN_MAX_BACKOFF_SECS: u64 = 300;
/// After this many consecutive rejoin attempts the counter resets so the
/// backoff does not grow unbounded.
const REJOIN_MAX_ATTEMPTS: u32 = 5;

/// Debounce delay before displaying the `/cofl bz l` profit summary (seconds).
/// Coflnet sends each flip as a separate chat message; we wait for the full list
/// to arrive before computing and displaying the total.
const BZ_LIST_DEBOUNCE_SECS: u64 = 2;

/// Delay (seconds) before sending `/cofl bz l` after a SELL order is filled.
/// Coflnet needs a brief window to register the completed flip in its database
/// before the list is requested; 3 seconds covers typical processing latency.
const BZ_LIST_REQUEST_DELAY_SECS: u64 = 3;

/// Seconds in one day — used to convert elapsed seconds to fractional days
/// for Coflnet `/cofl profit` and `/cofl bz h` day-range queries.
const SECS_PER_DAY: f64 = 86400.0;

/// Maximum allowed gap (in seconds) between the last session save and the
/// current startup.  If the gap is larger, the previous session time is
/// discarded so that uptime reflects the *current* session only.
/// A quick restart (crash, manual kill-and-relaunch) within this window
/// carries over the accumulated time; an account switch or long pause resets it.
const MAX_SESSION_GAP_SECS: u64 = 5 * 60; // 5 minutes

/// Extra delay (seconds) added after `BZ_LIST_REQUEST_DELAY_SECS` when
/// requesting `/cofl bz h` after a SELL order is **collected** (vs filled).
/// The collection happens later than the fill, so Coflnet needs slightly
/// more time to register the completed profit.
const BZ_PROFIT_QUERY_EXTRA_DELAY_SECS: u64 = 2;

/// Buffer seconds added past midnight UTC before re-enabling bazaar flips
/// after the daily sell value limit reset — ensures the server-side reset
/// has fully propagated.
const DAILY_LIMIT_RESET_BUFFER_SECS: u64 = 5;

/// How long SkyBlock is treated as down after a "maintenance" line is seen in
/// chat. While this window is active the island guard stops sending `/play sb`
/// (which would just bounce), and the stall guard treats inactivity as expected
/// rather than a frozen connection. It auto-clears so the bot resumes on its own
/// once the server is back — no manual intervention needed.
const MAINTENANCE_COOLDOWN_SECS: i64 = 5 * 60;
/// Hard ceiling on one maintenance offline wait. The status page normally ends
/// it much sooner (see `hypixel_status::reconnect_decision`).
const MAINTENANCE_MAX_OFFLINE_SECS: u64 = 12 * 60 * 60;

/// No GUI window opening for this long is treated as a suspected stall. The bot
/// opens windows constantly in normal operation (bazaar order management, flip
/// purchases, sell/claim), so a long silence means the connection is very likely
/// frozen or the bot was quietly booted to limbo.
const STALL_THRESHOLD_SECS: i64 = 15 * 60; // 15 minutes
/// How often the stall guard re-checks the activity heartbeat.
const STALL_CHECK_INTERVAL_SECS: u64 = 60;
/// Startup grace before the stall guard starts watching, so the initial
/// join/startup workflow isn't mistaken for a stall.
const STALL_GRACE_SECS: u64 = 120;
/// After a soft rejoin recovery, wait this long before re-checking so a live
/// session has time to open a window and clear the stall on its own.
const STALL_RECOVERY_GRACE_SECS: u64 = 90;
/// Consecutive stall detections before we give up on soft recovery and restart
/// the whole process for a clean session.
const STALL_MAX_ATTEMPTS: u32 = 3;

/// Epoch-millis until which SkyBlock is considered under maintenance / down.
/// Set from chat when a maintenance line appears; read by the island and stall
/// guards. 0 = not in maintenance.
static MAINTENANCE_UNTIL_MS: AtomicI64 = AtomicI64::new(0);

/// Epoch-millis of the last sign of life from the game connection (a window
/// opening, spawn, or startup completing). Drives the stall guard. 0 = not yet
/// seeded.
static LAST_ACTIVITY_MS: AtomicI64 = AtomicI64::new(0);

/// Current wall-clock time in epoch-millis.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Record that SkyBlock looks down for maintenance. Returns `true` only on the
/// transition from "up" to "down" so callers can notify exactly once per outage
/// instead of on every repeated maintenance line.
fn note_maintenance() -> bool {
    let was_down = skyblock_in_maintenance();
    MAINTENANCE_UNTIL_MS.store(
        now_ms() + MAINTENANCE_COOLDOWN_SECS * 1000,
        Ordering::Release,
    );
    !was_down
}

/// Whether SkyBlock is currently within a maintenance cooldown window.
fn skyblock_in_maintenance() -> bool {
    now_ms() < MAINTENANCE_UNTIL_MS.load(Ordering::Acquire)
}

/// Mark the game connection as alive right now (heartbeat for the stall guard).
fn mark_activity() {
    LAST_ACTIVITY_MS.store(now_ms(), Ordering::Release);
}

/// Seconds since the last sign of life. Returns 0 before the heartbeat is seeded
/// so a fresh, not-yet-active bot is never flagged as stalled.
fn secs_since_activity() -> i64 {
    let last = LAST_ACTIVITY_MS.load(Ordering::Acquire);
    if last == 0 {
        0
    } else {
        (now_ms() - last) / 1000
    }
}

/// The sidebar's location icon. Hypixel used `⏣` (U+23E3); it now sends a
/// private-use codepoint that its resource pack draws as the same icon
/// (U+E067, seen 2026-11-19 as " \u{e067} Village" / " \u{e067} Your Island").
/// Matching only `⏣` made every area unreadable: after a "Game Update"
/// evacuation to the Hub the island guard saw "not in SkyBlock", hopped
/// /lobby -> /play sb, landed in the Hub again, and restarted the process.
fn is_area_glyph(c: char) -> bool {
    c == '⏣' || ('\u{E000}'..='\u{F8FF}').contains(&c)
}

/// Best-effort current SkyBlock area from the scoreboard: the line that starts
/// with the area glyph (see [`is_area_glyph`]), glyph stripped. Returns `None`
/// when no area line is present (main lobby, limbo).
fn current_skyblock_area(lines: &[String]) -> Option<String> {
    lines.iter().find_map(|l| {
        let clean = frikadellen_baf::logging::remove_color_codes(l);
        let mut chars = clean.trim_start().chars();
        if !chars.next().is_some_and(is_area_glyph) {
            return None;
        }
        let area = chars.as_str().trim();
        (!area.is_empty()).then(|| area.to_string())
    })
}

/// The sidebar says the bot is home: its own island, or any island while
/// visitfriend is active (a friend's island shows "⏣ <name>'s Island").
fn sidebar_shows_home(lines: &[String]) -> bool {
    lines.iter().any(|l| l.contains("Your Island"))
        || (frikadellen_baf::visitfriend::active_friend().is_some()
            && current_skyblock_area(lines)
                .map(|a| a.contains("Island"))
                .unwrap_or(false))
}

/// How the island guard tries to get home this round.
#[derive(Debug, PartialEq, Eq)]
enum IslandRoute<'a> {
    /// Inside SkyBlock (in this area): a plain /is.
    IslandCommand(&'a str),
    /// Outside SkyBlock, or the last /is did not land: /lobby → /play sb.
    PlaySkyblock,
}

/// `area` is the sidebar's ⏣ area, `None` outside SkyBlock. `island_miss`: the
/// previous round's /is from that area did not reach the island, so the sidebar
/// may be stale (limbo keeps the last one) and a real rejoin is needed.
fn island_guard_route(area: Option<&str>, island_miss: bool) -> IslandRoute<'_> {
    match area {
        Some(a) if !island_miss => IslandRoute::IslandCommand(a),
        _ => IslandRoute::PlaySkyblock,
    }
}

/// Outcome of one /lobby → /play sb attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkyblockTransfer {
    /// The sidebar shows a SkyBlock area.
    Arrived,
    /// Hypixel answered with the maintenance notice.
    Maintenance,
    /// The bot left Idle (a flip or workflow started), attempt abandoned.
    Interrupted,
    /// No SkyBlock sidebar within the timeout.
    Stalled,
}

/// Seconds to wait for the SkyBlock sidebar after /play sb. Hypixel normally
/// moves the player within a few seconds; a stalled config phase never does.
const TRANSFER_ARRIVAL_TIMEOUT_SECS: u64 = 25;
/// Consecutive stalled /play sb attempts before restarting for a fresh login.
const TRANSFER_STALL_RESTART_AFTER: u32 = 2;

/// Send /lobby, then /play sb, and wait for the SkyBlock sidebar. Never sends
/// /is: the caller does that only after `Arrived`.
async fn transfer_to_skyblock(
    bot: &BotClient,
    queue: &frikadellen_baf::state::CommandQueue,
) -> SkyblockTransfer {
    use frikadellen_baf::types::{BotState, CommandPriority, CommandType};
    for (cmd, settle_secs) in [("/lobby", 5u64), ("/play sb", 0)] {
        if skyblock_in_maintenance() {
            return SkyblockTransfer::Maintenance;
        }
        if bot.state() != BotState::Idle {
            return SkyblockTransfer::Interrupted;
        }
        queue.enqueue(
            CommandType::SendChat {
                message: cmd.to_string(),
            },
            CommandPriority::High,
            false,
        );
        sleep(Duration::from_secs(settle_secs)).await;
    }
    for _ in 0..TRANSFER_ARRIVAL_TIMEOUT_SECS {
        sleep(Duration::from_secs(1)).await;
        if skyblock_in_maintenance() {
            return SkyblockTransfer::Maintenance;
        }
        if current_skyblock_area(&bot.get_scoreboard_lines()).is_some() {
            return SkyblockTransfer::Arrived;
        }
        if bot.state() != BotState::Idle {
            return SkyblockTransfer::Interrupted;
        }
    }
    SkyblockTransfer::Stalled
}

fn should_enqueue_periodic_auction_claim(
    bot_state: frikadellen_baf::types::BotState,
    queue_empty: bool,
) -> bool {
    bot_state.allows_commands() && queue_empty
}

/// Path to azalea's Microsoft-auth cache — the SAME file `Account::microsoft`
/// writes to (`<.minecraft>/azalea-auth.json`). This is where the "it still
/// remembers my previous login" tokens live; the file sits under `~/.minecraft`,
/// NOT the app directory, which is why deleting program logs / redownloading the
/// bot never clears it.
fn azalea_auth_cache_path() -> Option<std::path::PathBuf> {
    minecraft_folder_path::minecraft_dir().map(|d| d.join("azalea-auth.json"))
}

/// Remove cached Microsoft auth entries from azalea's auth cache so the next
/// start prompts a fresh device-code sign-in (letting the user switch accounts).
///
/// `keys` are the account cache-keys to drop (the IGNs the bot logs in with).
/// An empty `keys` slice clears the ENTIRE cache. Returns the number of entries
/// removed (0 if the file is absent or nothing matched).
fn clear_azalea_auth_cache(keys: &[String]) -> std::io::Result<usize> {
    let Some(path) = azalea_auth_cache_path() else {
        return Ok(0);
    };
    if !path.exists() {
        return Ok(0);
    }
    // Wipe-all: drop the whole file.
    if keys.is_empty() {
        let count = std::fs::read_to_string(&path)
            .ok()
            .and_then(|c| serde_json::from_str::<Vec<serde_json::Value>>(&c).ok())
            .map(|a| a.len())
            .unwrap_or(0);
        std::fs::remove_file(&path)?;
        return Ok(count);
    }
    let contents = std::fs::read_to_string(&path)?;
    let mut arr: Vec<serde_json::Value> = serde_json::from_str(&contents).unwrap_or_default();
    let before = arr.len();
    let key_set: std::collections::HashSet<String> =
        keys.iter().map(|k| k.trim().to_lowercase()).collect();
    // azalea serialises the key as `cache_key` (older caches used `email`).
    arr.retain(|entry| {
        let ck = entry
            .get("cache_key")
            .or_else(|| entry.get("email"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        !key_set.contains(&ck.trim().to_lowercase())
    });
    let removed = before - arr.len();
    if removed > 0 {
        if arr.is_empty() {
            std::fs::remove_file(&path)?;
        } else {
            std::fs::write(&path, serde_json::to_string_pretty(&arr)?)?;
        }
    }
    Ok(removed)
}

fn should_drop_bazaar_command_during_ah_pause(
    command_type: &frikadellen_baf::types::CommandType,
    bazaar_flips_paused: bool,
    inventory_full: bool,
) -> bool {
    if !bazaar_flips_paused {
        return false;
    }
    match command_type {
        // Never place new bazaar BUY orders while AH flips are incoming.
        frikadellen_baf::types::CommandType::BazaarBuyOrder { .. } => true,
        // Sells wait too: COFL recommends them again from the next inventory
        // upload. With a full inventory they go through, for the same reason
        // as ManageOrders below.
        frikadellen_baf::types::CommandType::BazaarSellOrder { .. } => !inventory_full,
        // Normally defer ManageOrders during the AH flip window. BUT when the
        // inventory is full the bot won't buy AH flips anyway, and it MUST keep
        // managing orders (collecting fills, freeing order/inventory space) to
        // escape the full-inventory deadlock — so don't defer it then.
        frikadellen_baf::types::CommandType::ManageOrders { .. } => !inventory_full,
        _ => false,
    }
}

/// Longest a listing/claim is held for the AH flip window (it normally ends
/// about 20 s after the countdown; a listing's hold starts up to 9 s before).
const AH_WINDOW_HOLD_MAX_SECS: u64 = 40;

/// Auction House GUI work that can wait until the AH flip window is over:
/// buys can't interrupt it, and it needs several seconds of GUI time.
fn holds_for_ah_flip_window(command_type: &frikadellen_baf::types::CommandType) -> bool {
    matches!(
        command_type,
        frikadellen_baf::types::CommandType::SellToAuction { .. }
            | frikadellen_baf::types::CommandType::ClaimSoldItem
            | frikadellen_baf::types::CommandType::ClaimPurchasedItem
            | frikadellen_baf::types::CommandType::CancelAuction { .. }
    )
}

/// Apply the bazaar BUY gates (src/bazaar_gates.rs) to a Coflnet buy
/// recommendation: returns the price and amount to place, or None (logged).
#[allow(clippy::too_many_arguments)]
fn gate_bazaar_buy(
    name: &str,
    tag: Option<&str>,
    price: f64,
    amount: u64,
    tracker: &frikadellen_baf::bazaar_tracker::BazaarOrderTracker,
    empty_slots: u8,
    unstackable: bool,
    inventory_json: Option<String>,
    cfg: &frikadellen_baf::bazaar_gates::BuyGateConfig,
) -> Option<(f64, u64)> {
    use frikadellen_baf::bazaar_gates::{decide_buy, is_no_exit, BuyDecision, Exposure};
    // The cap: at most `bazaar_max_inventory_stacks` (6) inventory
    // slots of bazaar items; at the cap, sell those before buying more.
    if let Some(stacks) = frikadellen_baf::bazaar_cleanup::at_stack_cap(inventory_json.as_deref()) {
        static LAST_LOG: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        let mut last = LAST_LOG.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
            info!(
                "[BzGate] Not buying bazaar flips: {} inventory slots hold bazaar items (max {}) — selling those first",
                stacks,
                frikadellen_baf::bazaar_cleanup::MAX_INVENTORY_STACKS.load(Ordering::Relaxed)
            );
            *last = Some(std::time::Instant::now());
        } else {
            debug!(
                "[BzGate] Not buying {}: bazaar stack cap reached ({})",
                name, stacks
            );
        }
        return None;
    }
    use frikadellen_baf::{bazaar_ledger as ledger, bazaar_market as market};
    let key = frikadellen_baf::bazaar_cleanup::norm(name).to_lowercase();
    let orders = tracker.get_orders();
    let same = |n: &str| frikadellen_baf::bazaar_cleanup::norm(n).to_lowercase() == key;
    let open_buy = orders.iter().any(|o| o.is_buy_order && same(&o.item_name));
    let offered: u64 = orders
        .iter()
        .filter(|o| !o.is_buy_order && same(&o.item_name))
        .map(|o| o.amount)
        .sum();
    let exposure = Exposure {
        open_buy,
        held_units: ledger::held_units(name).max(offered),
        avg_cost: ledger::avg_cost(name),
        no_exit: is_no_exit(name),
    };
    let resolved_tag = tag
        .map(str::to_string)
        .or_else(|| market::tag_for_name(name));
    let fresh = market::age().is_some_and(|a| a < Duration::from_secs(300));
    let quote = if fresh {
        resolved_tag.as_deref().and_then(market::quote_by_tag)
    } else {
        None
    };
    let median = resolved_tag.as_deref().and_then(market::median_mid_24h);
    let median_spread = resolved_tag.as_deref().and_then(market::median_spread_24h);
    let max_units = if unstackable {
        // Each unstackable unit takes a slot; keep 2 free for AH work.
        (empty_slots as u64).saturating_sub(2)
    } else {
        128
    };
    if max_units == 0 {
        info!(
            "[BzGate] Not buying {}: no inventory room for unstackable units",
            name.trim()
        );
        return None;
    }
    match decide_buy(
        name,
        resolved_tag.as_deref(),
        price,
        amount,
        quote,
        median,
        median_spread,
        exposure,
        max_units,
        cfg,
    ) {
        BuyDecision::Buy {
            price_per_unit,
            amount: a,
        } => {
            if a != amount || (price_per_unit - price).abs() > 0.01 {
                info!(
                    "[BzGate] {}: Coflnet x{} @ {:.1} → x{} @ {:.1}",
                    name.trim(),
                    amount,
                    price,
                    a,
                    price_per_unit
                );
            }
            Some((price_per_unit, a))
        }
        BuyDecision::Skip(why) => {
            info!("[BzGate] Not buying {}: {}", name.trim(), why);
            None
        }
    }
}

/// Whether bazaar lots should leave the inventory rather than wait for the
/// rest of their buy order: the stack cap is reached or few slots are free.
fn bazaar_sells_need_room(bot: &frikadellen_baf::bot::BotClient) -> bool {
    bot.empty_slot_count() < frikadellen_baf::bazaar_tracker::BAZAAR_BUY_MIN_FREE_SLOTS
        || frikadellen_baf::bazaar_cleanup::at_stack_cap(bot.get_cached_inventory_json().as_deref())
            .is_some()
}

/// Commands that still run during a short in-session pause: AH buys (top
/// priority, never delayed), plain chat and the island guard's return to the
/// island. Bazaar, listing and claim GUI work waits until the pause is over.
fn runs_during_short_pause(command_type: &frikadellen_baf::types::CommandType) -> bool {
    matches!(
        command_type,
        frikadellen_baf::types::CommandType::PurchaseAuction { .. }
            | frikadellen_baf::types::CommandType::SendChat { .. }
            | frikadellen_baf::types::CommandType::GoToIsland
            // Listing and claiming keep the inventory free for AH buys.
            | frikadellen_baf::types::CommandType::SellToAuction { .. }
            | frikadellen_baf::types::CommandType::ClaimSoldItem
            | frikadellen_baf::types::CommandType::ClaimPurchasedItem
    )
}

/// Commands that may run while the bot is in Limbo: the ones that lead back.
fn runs_in_limbo(command_type: &frikadellen_baf::types::CommandType) -> bool {
    match command_type {
        frikadellen_baf::types::CommandType::GoToIsland => true,
        frikadellen_baf::types::CommandType::SendChat { message } => matches!(
            message.split_whitespace().next(),
            Some("/lobby" | "/l" | "/play" | "/hub" | "/skyblock")
        ),
        _ => false,
    }
}

/// Longest a bed flip's own wait may stretch its command timeout.
const PURCHASE_BED_WAIT_MAX_MS: i64 = 25_000;

/// Queue timeout of an AH buy: 10 s, plus the time left until the bed lifts.
/// With a flat 10 s a bed 16.6 s away was given up before it could be bought:
/// Confirm Purchase then opened while Idle and nothing clicked it.
fn purchase_timeout_secs(purchase_at_ms: Option<i64>, now_ms: i64) -> u64 {
    let left_ms = purchase_at_ms.map_or(0, |at| {
        at.saturating_sub(now_ms).clamp(0, PURCHASE_BED_WAIT_MAX_MS)
    });
    10 + (left_ms as u64).div_ceil(1_000)
}

/// Flip tracker entry: (flip, actual_buy_price, purchase_instant, flip_receive_instant)
/// Entries are added when ItemPurchased fires; received flips wait in `flip_offers`.
/// flip_receive_instant is set when the flip is received and never changed (used for buy-speed).
type FlipTrackerMap = Arc<Mutex<HashMap<String, (Flip, u64, Instant, Instant)>>>;

/// Take the received flip that "You purchased `item_name` for `price`" is
/// about. Flip names can end in Coflnet's markers ("§c.", "!", "-us"), which
/// the chat line lacks; of several offers the one at that price, then the
/// newest, wins.
fn take_offer(
    offers: &mut HashMap<String, (Flip, Instant)>,
    item_name: &str,
    price: u64,
) -> Option<(Flip, Instant)> {
    let wanted = frikadellen_baf::challenge::item_key(item_name);
    let key = offers
        .iter()
        .filter(|(k, _)| frikadellen_baf::challenge::item_key(k) == wanted)
        .max_by_key(|(_, (flip, at))| (flip.starting_bid == price, *at))
        .map(|(k, _)| k.clone())?;
    offers.remove(&key)
}

/// A name's entry in the flip tracker. Coflnet's listing names can carry
/// markers the flip name lacks ("-us", "!", "."), so a direct key miss falls
/// back to the marker-free key.
fn tracker_entry<'a>(
    tracked: &'a HashMap<String, (Flip, u64, Instant, Instant)>,
    item_name: &str,
) -> Option<&'a (Flip, u64, Instant, Instant)> {
    let key = frikadellen_baf::utils::remove_minecraft_colors(item_name).to_lowercase();
    tracked.get(&key).or_else(|| {
        let wanted = frikadellen_baf::challenge::item_key(item_name);
        tracked
            .iter()
            .find(|(k, _)| frikadellen_baf::challenge::item_key(k) == wanted)
            .map(|(_, e)| e)
    })
}

/// What the bot paid for ONE `item_name` and the flip's target, for a price
/// floor. `None` when it wasn't bought, or was bought as a stack (the price
/// is for all of it).
fn tracked_unit_buy(tracker: &FlipTrackerMap, item_name: &str) -> Option<(u64, u64)> {
    let t = tracker.lock().ok()?;
    let entry = tracker_entry(&t, item_name)?;
    (entry.1 > 0 && !frikadellen_baf::listing_guard::has_count_prefix(&entry.0.item_name))
        .then_some((entry.1, entry.0.target))
}

/// Whether `item_name` is the only copy the bot has, in the inventory and on
/// the AH. The tracker keeps one buy price per name (the last buy's), so with
/// several copies it can be another copy's. An unknown AH counts as "no".
fn is_only_copy(
    held: &[frikadellen_baf::listing_guard::HeldItem],
    my_auctions_json: Option<&str>,
    item_name: &str,
) -> bool {
    let wanted = frikadellen_baf::challenge::item_key(item_name);
    let same = |n: &str| frikadellen_baf::challenge::item_key(n) == wanted;
    let in_inventory = held
        .iter()
        .filter(|h| h.name.as_deref().is_some_and(same))
        .count();
    in_inventory == 1
        && my_auctions_json.is_some_and(|json| {
            !frikadellen_baf::ah_slot_swap::active_listings(json)
                .iter()
                .any(|l| same(&l.item_name))
        })
}

/// Recover a bought item's originating finder and expected profit (coins) from
/// the flip tracker, for the do_not_relist blocklist. Key is the color-stripped
/// lowercased item name (how flips are tracked). Profit = target − buy − AH fee,
/// matching the purchase-webhook figure. Returns (None, None) when the flip is
/// not tracked (e.g. bought in a previous session) — callers then gate on item
/// id only. Applies to both COFL and finder flips.
fn tracked_finder_profit(
    tracker: &FlipTrackerMap,
    item_name: &str,
) -> (Option<String>, Option<i64>) {
    match tracker.lock() {
        Ok(t) => match tracker_entry(&t, item_name) {
            Some(entry) => {
                let buy = entry.1;
                let target = entry.0.target;
                let profit = if buy > 0 && target > 0 {
                    Some(target as i64 - buy as i64 - calculate_ah_fee(target) as i64)
                } else {
                    None
                };
                (entry.0.finder.clone(), profit)
            }
            None => (None, None),
        },
        Err(_) => (None, None),
    }
}

/// Record a Coflnet flip with the challenge tracker (every copy, before the
/// uuid dedupe). True when it is Coflnet's correction of a challenge flip
/// (same auction again, target = starting bid) or a later copy of one: such a
/// flip is never bought, and the first one is not bought or listed at its
/// fake target from now on.
fn is_challenge_correction(f: &Flip, uuid: &str) -> bool {
    use frikadellen_baf::challenge::{observe_flip, FlipObservation};
    match observe_flip(uuid, &f.item_name, f.starting_bid, f.target) {
        FlipObservation::Correction {
            item_name,
            previous_target,
            corrected_target,
        } => {
            warn!(
                "[Challenge] Coflnet corrected the flip for {} ({}): target {} -> {} (overvalued on purpose). Not buying it; a bought one is listed at no more than {}",
                item_name, uuid, previous_target, corrected_target, corrected_target
            );
            print_mc_chat(&format!(
                "§f[§4BAF§f]: §c⚠ Coflnet challenge flip: §r{}§r §7was overvalued on purpose (target {} → {})",
                item_name,
                format_coins(previous_target as i64),
                format_coins(corrected_target as i64)
            ));
            true
        }
        FlipObservation::AlreadyCorrected => {
            debug!("[Challenge] Flip {} was corrected earlier — dropped", uuid);
            true
        }
        FlipObservation::First | FlipObservation::Repeat => false,
    }
}

/// The bought flip a COFL listing of `item_name` comes from, as (auction uuid,
/// when the flip arrived, buy price). `None` when it is not tracked or was
/// not bought. Coflnet's listing names can carry markers the flip name lacks
/// ("-us", "!", "."), so a direct key miss falls back to the marker-free key.
fn tracked_bought_flip(
    tracker: &FlipTrackerMap,
    item_name: &str,
) -> Option<(Option<String>, Instant, u64)> {
    let key = frikadellen_baf::utils::remove_minecraft_colors(item_name).to_lowercase();
    let t = tracker.lock().ok()?;
    let entry = t.get(&key).or_else(|| {
        let wanted = frikadellen_baf::challenge::item_key(item_name);
        t.iter()
            .find(|(k, _)| frikadellen_baf::challenge::item_key(k) == wanted)
            .map(|(_, e)| e)
    })?;
    (entry.1 > 0).then(|| (entry.0.uuid.clone(), entry.3, entry.1))
}

/// How long to hold a COFL listing of a freshly bought item, so a Coflnet
/// challenge correction (sent 10 s after the flip) can still arrive.
fn challenge_settle_wait(tracker: &FlipTrackerMap, item_name: &str) -> Duration {
    tracked_bought_flip(tracker, item_name)
        .map(|(_, received_at, _)| frikadellen_baf::challenge::settle_wait(received_at.elapsed()))
        .unwrap_or(Duration::ZERO)
}

/// Buy price, seconds since the buy and Coflnet's estimated profit
/// (target − buy − AH fee) of a tracked bought flip, by item name (slot swap).
fn tracked_buy_facts(tracker: &FlipTrackerMap, item_name: &str) -> Option<(u64, u64, i64)> {
    let wanted = frikadellen_baf::challenge::item_key(item_name);
    let t = tracker.lock().ok()?;
    let entry = t.get(&wanted).or_else(|| {
        t.iter()
            .find(|(k, _)| frikadellen_baf::challenge::item_key(k) == wanted)
            .map(|(_, e)| e)
    })?;
    let (flip, buy, purchased_at, _) = entry;
    if *buy == 0 || flip.target == 0 {
        return None;
    }
    let profit = flip.target as i64 - *buy as i64 - calculate_ah_fee(flip.target) as i64;
    Some((*buy, purchased_at.elapsed().as_secs(), profit))
}

/// Mineflayer slot (9–44) of the single item named `item_name` in the
/// cached inventory JSON.
fn inventory_slot_of(inventory_json: &str, item_name: &str) -> Option<u64> {
    let inv: serde_json::Value = serde_json::from_str(inventory_json).ok()?;
    let wanted = frikadellen_baf::challenge::item_key(item_name);
    inv.get("slots")?
        .as_array()?
        .iter()
        .enumerate()
        .filter(|(i, _)| (9..=44).contains(i))
        .find(|(_, it)| {
            it.get("count").and_then(|c| c.as_u64()).unwrap_or(1) == 1
                && it
                    .get("displayName")
                    .and_then(|n| n.as_str())
                    .is_some_and(|n| frikadellen_baf::challenge::item_key(n) == wanted)
        })
        .map(|(i, _)| i as u64)
}

/// The price to list an item at. Coflnet prices a listing from the flips it
/// sent, so an item bought from a challenge flip (overvalued on purpose)
/// would go up at the fake target and not sell. Such a listing is capped at
/// the corrected target (what we paid) or the dialog's "sell at/under" price
/// when that is higher. Any other listing keeps `price`.
fn challenge_capped_price(tracker: &FlipTrackerMap, item_name: &str, price: u64) -> u64 {
    let Some((uuid, received_at, buy_price)) = tracked_bought_flip(tracker, item_name) else {
        return price;
    };
    match frikadellen_baf::challenge::listing_cap(
        uuid.as_deref(),
        item_name,
        received_at,
        buy_price,
    ) {
        Some((cap, flag)) if cap < price => {
            warn!(
                "[Challenge] Listing \"{}\" at {} instead of Coflnet's {} (bought for {}): {}",
                item_name,
                cap,
                price,
                buy_price,
                flag.describe()
            );
            print_mc_chat(&format!(
                "§f[§4BAF§f]: §e⚠ §r{}§r §7was a Coflnet challenge flip — listing at §6{}§7, not §6{}",
                item_name,
                format_coins(cap as i64),
                format_coins(price as i64)
            ));
            cap
        }
        _ => price,
    }
}

/// Resolve the epoch-ms timestamps reported for an `ItemPurchased` event.
///
/// `purchased_at_ms` is captured when the bot sees "Putting coins in escrow...";
/// the event itself arrives later on the "You purchased" chat line. `received_at_ms`
/// is derived from the event-handling time minus the flip's tracked age, so an
/// earlier escrow timestamp moves only purchasedAt, never receivedAt.
fn resolve_purchase_times(
    event_now_ms: i64,
    received_age_ms: u64,
    escrow_at_ms: Option<i64>,
) -> (i64, i64) {
    (
        event_now_ms - received_age_ms as i64,
        escrow_at_ms.unwrap_or(event_now_ms),
    )
}

/// Print a colorful ANSI startup banner to the terminal.
fn print_startup_banner() {
    const C: &str = "\x1b[96m"; // aqua
    const G: &str = "\x1b[93m"; // gold
    const D: &str = "\x1b[90m"; // dim
    const R: &str = "\x1b[0m";
    println!("{C}╔════════════════════════════════════════════╗{R}");
    println!("{C}║   {G}🐟 Frikadellen BAF{C}  —  Auction Flipper       ║{R}");
    println!("{C}║   {D}Hypixel Skyblock bazaar + AH automation{C}   ║{R}");
    println!("{C}╚════════════════════════════════════════════╝{R}");
    println!("{D}   v{VERSION}{R}");
}

/// Sleep up to `ms`, returning early (with `true`) the moment a Critical
/// command (an AH buy) is waiting. Wakes on the queue's enqueue notification
/// instead of polling, so a buy is picked up immediately rather than on the
/// next poll tick.
async fn rest_unless_critical(queue: &CommandQueue, ms: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    loop {
        // Register before checking so an enqueue in between is not missed.
        let woke = queue.notified();
        tokio::pin!(woke);
        if queue.critical_queued() {
            return true;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return false,
            _ = &mut woke => {}
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize logging
    init_logger()?;
    frikadellen_baf::logging::install_panic_hook();
    let _flush_logs_on_exit = frikadellen_baf::logging::FlushLogsOnDrop;

    // When this process is a managed VPS instance the backend launches it with a
    // vps_secret plus the owning user/instance identity in the environment. In
    // that case prefix every log line with `userId:instanceId` so a host running
    // several users' bots produces logs that can be told apart per user.
    if std::env::var("VPS_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .is_some()
    {
        let user_id = std::env::var("USER_ID")
            .or_else(|_| std::env::var("OWNER_ID"))
            .unwrap_or_default();
        let instance_id = std::env::var("INSTANCE_ID").unwrap_or_default();
        if !user_id.is_empty() || !instance_id.is_empty() {
            frikadellen_baf::logging::set_vps_log_prefix(&user_id, &instance_id);
        }
    }

    print_startup_banner();
    info!("Starting Frikadellen BAF v{}", VERSION);

    // Check for outdated version (non-loader users).
    // Runs synchronously before the main loop so the warning appears at the very top of the log.
    check_version_outdated().await;

    // Load or create configuration
    let config_loader = Arc::new(ConfigLoader::new());
    let mut config = config_loader.load()?;

    // Opt-in packet recording for the vanilla-client oracle (tools/vanilla-oracle).
    // Before the bot connects, so the login configuration phase is in the file.
    frikadellen_baf::bot::packet_dump::init(config.packet_dump);

    // A config that already has an ingame name is an existing install — never
    // re-run first-run onboarding prompts (e.g. auto-cookie) on it, even when a
    // newly-added field defaults to "not yet asked". Only a genuinely fresh
    // config (no ingame name) gets the setup wizard.
    let is_fresh_config = config.ingame_name.is_none();

    // Prompt for username if not set
    if config.ingame_name.is_none() {
        let name: String = Input::new()
            .with_prompt("Enter your ingame name(s) (comma-separated for multiple accounts)")
            .interact_text()?;
        config.ingame_name = Some(name);
        config_loader.save(&config)?;
    }

    // Ensure a stable instance id so the central backend recognises this bot
    // across reconnects.
    if config.instance_id.is_none() {
        config.instance_id = Some(uuid::Uuid::new_v4().to_string());
        config_loader.save(&config)?;
    }

    // AH/Bazaar flip enable/disable is now handled automatically by COFL
    // based on user settings — no need for local toggles or prompts.
    // We still accept the config values for backward compatibility, but they
    // are effectively always enabled.

    // Prompt for webhook URL if not yet configured (matches TypeScript configHelper.ts pattern
    // of adding new default values to existing config on first run of newer version)
    if is_fresh_config && config.webhook_url.is_none() {
        let wants_webhook = Confirm::new()
            .with_prompt("Configure Discord webhook for notifications? (optional)")
            .default(false)
            .interact()?;
        if wants_webhook {
            let url: String = Input::new()
                .with_prompt("Enter Discord webhook URL")
                .interact_text()?;
            config.webhook_url = Some(url);
        } else {
            // Mark as configured (empty = disabled) so we don't ask again
            config.webhook_url = Some(String::new());
        }
        config_loader.save(&config)?;
    }

    // Prompt for Discord ID if not yet configured (for pinging on legendary/divine flips and bans)
    if is_fresh_config && config.discord_id.is_none() {
        let wants_discord_id = Confirm::new()
            .with_prompt("Configure Discord user ID for ping notifications? (optional)")
            .default(false)
            .interact()?;
        if wants_discord_id {
            let id: String = Input::new()
                .with_prompt("Enter your Discord user ID")
                .interact_text()?;
            config.discord_id = Some(id);
        } else {
            config.discord_id = Some(String::new());
        }
        config_loader.save(&config)?;
    }

    // Prompt for auto-cookie on first run ONLY. A Booster Cookie is REQUIRED to
    // view auctions, so without automatic re-buying the bot stops flipping the
    // moment the cookie runs out. Existing installs are never asked (they keep
    // their current `auto_cookie` value, editable in config.toml) — gating on
    // `is_fresh_config` avoids re-onboarding a bot that already has a config.
    if is_fresh_config && !config.auto_cookie_prompted {
        let wants_cookie = Confirm::new()
            .with_prompt(
                "Auto-buy Booster Cookies so the bot never runs out? (needed to keep flipping)",
            )
            .default(true)
            .interact()?;
        if wants_cookie {
            let hours: u64 = Input::new()
                .with_prompt("Re-buy when the remaining cookie time drops below this many hours")
                .default(24u64)
                .interact_text()?;
            config.auto_cookie = hours;
        } else {
            config.auto_cookie = 0;
        }
        config.auto_cookie_prompted = true;
        config_loader.save(&config)?;
    }

    // Resolve the active ingame name.
    // When multiple names are configured, the account index is advanced at runtime by the
    // account-switching timer (see below) and the process restarts with exit(0) so that an
    // external supervisor (systemd, a shell loop, etc.) launches the next iteration.
    // We persist the current index in a small sidecar file next to the config so the next
    // invocation knows which account to start with.
    let ingame_names = config.ingame_names();
    if ingame_names.is_empty() {
        anyhow::bail!("No ingame name configured — please set ingame_name in config.toml");
    }

    // Read and advance the stored account index (wraps around the list).
    let account_index_path = match std::env::current_exe() {
        Ok(p) => p
            .parent()
            .map(|d| d.join("account_index"))
            .unwrap_or_else(|| std::path::PathBuf::from("account_index")),
        Err(_) => std::path::PathBuf::from("account_index"),
    };

    let current_account_index: usize = if ingame_names.len() > 1 {
        match std::fs::read_to_string(&account_index_path) {
            Ok(s) => s.trim().parse::<usize>().unwrap_or(0) % ingame_names.len(),
            Err(_) => 0,
        }
    } else {
        0
    };

    let ingame_name = ingame_names[current_account_index].clone();

    // Parse and store the SOCKS5 proxy for every game-adjacent connection:
    // Minecraft + Mojang session auth + Hypixel/Mojang HTTP. Must happen
    // before anything connects, and AFTER the active account is known: a
    // `account_proxies.<ign>` entry overrides the global `proxy_*` fields for
    // this account. Account switches restart the process, so the next
    // account's proxy resolves on the next launch.
    frikadellen_baf::utils::proxy::init(&config, &ingame_name);

    // ---- Session time persistence ----
    // Load the accumulated running time for this account from a sidecar JSON file.
    // Only carry over previous time if the last save was recent (within
    // MAX_SESSION_GAP_SECS), i.e. the user quickly restarted the macro.
    // Account switches and long pauses reset uptime to 0.
    let session_times_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("session_times.json")))
        .unwrap_or_else(|| std::path::PathBuf::from("session_times.json"));
    // Sidecar file for persisting AH/BZ profit totals across restarts (e.g. rest breaks).
    let profit_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("profit_stats.json")))
        .unwrap_or_else(|| std::path::PathBuf::from("profit_stats.json"));
    // Sidecar file for bought-but-unsold flips, so "Time to Sell" / profit / ROI
    // on the sold webhook survive a rest-break restart (see save_flip_tracker).
    let flip_tracker_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("flip_tracker.json")))
        .unwrap_or_else(|| std::path::PathBuf::from("flip_tracker.json"));
    // Did the previous process exit to take a humanization rest break? Those
    // gaps are the SAME session deliberately paused, so uptime and profit both
    // survive them however long they are. Read before `clear_rest_break_marker`
    // below deletes the marker.
    let after_rest_break = resumed_from_rest_break(&ingame_name);
    // Was this restart triggered by an account switch (web panel button or the
    // automatic rotation timer)? A switch starts a FRESH session for the
    // incoming account — profit AND uptime reset to 0 — even when the restart
    // lands inside the 5-minute quick-restart window that would otherwise carry
    // them. Consumed once here (deletes the marker).
    let switched_account = frikadellen_baf::session::take_account_switch(&ingame_name);
    if switched_account {
        info!(
            "[AccountSwitch] Fresh session for {} — profit and uptime reset to 0",
            ingame_name
        );
    }
    let previous_session_secs: u64 = {
        let times = load_session_times(&session_times_path);
        if switched_account {
            0
        } else if let Some(entry) = times.get(&ingame_name) {
            let now = unix_now();
            let gap = now.saturating_sub(entry.saved_at);
            if gap <= MAX_SESSION_GAP_SECS || after_rest_break {
                entry.secs
            } else {
                info!(
                    "Session gap for {} is {}s (>{} max) — starting fresh session",
                    ingame_name, gap, MAX_SESSION_GAP_SECS
                );
                0
            }
        } else {
            0
        }
    };
    if previous_session_secs > 0 {
        info!(
            "Resumed session for {} — previous accumulated time: {}s ({:.2}h)",
            ingame_name,
            previous_session_secs,
            previous_session_secs as f64 / 3600.0
        );
    }

    // ── Pending humanization rest break ─────────────────────────────────────
    // The actual WAIT happens further down, right after the web control panel
    // has started (search for "wait out the remaining rest break"). The panel
    // must stay reachable for the whole break: the break is a full process
    // restart, and a panel that dies for hours with the bot is exactly what it
    // exists to prevent. Here we only read how long is left.
    //
    // A marker for an unfinished break stays on disk until the wait is over.
    // Deleting it here meant any restart during the break (`baf restart`, an
    // update, a crash, a reboot) forgot the break and logged straight in.
    // Finished breaks and markers of another account are removed right away.
    let pending_break_secs = pending_rest_break_secs(&ingame_name);
    let pending_maintenance =
        pending_break_secs.is_some() && pending_break_is_maintenance(&ingame_name);
    if pending_break_secs.is_none() {
        clear_rest_break_marker();
    }

    info!(
        "Configuration loaded for player: {} (account {}/{})",
        ingame_name,
        current_account_index + 1,
        ingame_names.len()
    );
    info!(
        "AH Flips: {}",
        if config.enable_ah_flips {
            "ENABLED"
        } else {
            "DISABLED"
        }
    );
    info!(
        "Bazaar Flips: {}",
        if config.enable_bazaar_flips {
            "ENABLED"
        } else {
            "DISABLED"
        }
    );
    info!(
        "Remove Drill Parts: {}",
        if config.remove_drill_parts {
            "ENABLED"
        } else {
            "DISABLED"
        }
    );
    frikadellen_baf::bot::set_remove_drill_parts(config.remove_drill_parts);
    match &config.visitfriend {
        Some(friend) if !friend.trim().is_empty() => {
            info!("Visit Friend: flipping on {}'s island", friend.trim())
        }
        _ => info!("Visit Friend: DISABLED (flipping on own island)"),
    }
    frikadellen_baf::visitfriend::configure(config.visitfriend.clone());
    info!("Web GUI Port: {}", config.web_gui_port);

    // Check whether the web GUI port is allowed through UFW (Linux firewall).
    // Only warn on Linux where UFW is commonly used.
    #[cfg(target_os = "linux")]
    check_ufw_port(config.web_gui_port);

    // Proxy state was parsed and logged by `utils::proxy::init` right after
    // the active account was resolved (per-account overrides keyed on it).

    // Initialize command queue
    let command_queue = CommandQueue::new();

    // Bazaar-flip pause flag (matches TypeScript bazaarFlipPauser.ts).
    // Set to true for 20 seconds when a `countdown` message arrives (AH flips incoming).
    let bazaar_flips_paused = Arc::new(AtomicBool::new(false));
    // Unix-millis deadline until which the bazaar stays paused. Repeated rapid
    // `countdown` messages just extend this deadline instead of each spawning a
    // resume task (which spammed "Bazaar flips resumed" and churned pause state).
    let bazaar_pause_until = Arc::new(std::sync::atomic::AtomicU64::new(0));

    // Master macro pause — web panel can set this to pause all command processing.
    let macro_paused = Arc::new(AtomicBool::new(false));

    // Runtime enable flags for AH / Bazaar flipping.  Initialized from config
    // (both default to true) so an explicit `enable_*_flips = false` is honored:
    // when bazaar flipping is disabled the bot must not run the destructive
    // startup order management or auto-manage orders on fills — it only checks
    // existing orders.  The web panel can still toggle these at runtime.
    let enable_ah_flips = Arc::new(AtomicBool::new(config.enable_ah_flips));
    let enable_bazaar_flips = Arc::new(AtomicBool::new(config.enable_bazaar_flips));
    frikadellen_baf::bazaar_cleanup::ENABLED
        .store(config.startup_bazaar_cleanup, Ordering::Relaxed);
    frikadellen_baf::bazaar_cleanup::HUGE_FLIP_PROFIT
        .store(config.startup_cleanup_huge_flip_profit, Ordering::Relaxed);
    frikadellen_baf::bazaar_cleanup::INSTASELL_LEFTOVERS
        .store(config.bazaar_instasell_leftovers, Ordering::Relaxed);
    frikadellen_baf::bazaar_cleanup::TAX_PERCENT_BITS
        .store(config.bazaar_tax_rate.to_bits(), Ordering::Relaxed);
    frikadellen_baf::bazaar_cleanup::MAX_INVENTORY_STACKS
        .store(config.bazaar_max_inventory_stacks, Ordering::Relaxed);
    // Buy-order max age, sell relist age and tax for the repricing rules.
    frikadellen_baf::bazaar_pricing::configure(
        config.bazaar_buy_order_max_minutes,
        config.bazaar_sell_relist_minutes,
        config.bazaar_tax_rate,
    );
    frikadellen_baf::bazaar_pricing::configure_sell_lists(
        &config.bazaar_sell_at_market_items,
        &config.bazaar_never_sell_items,
    );
    {
        // Live bazaar prices/volumes for the buy gates and sell floors
        // (refreshes once a minute, never during the AH flip window).
        let paused = bazaar_flips_paused.clone();
        frikadellen_baf::bazaar_market::spawn_refresher(move || paused.load(Ordering::Relaxed));
    }
    {
        // Mirror the live bazaar switch for the cleanup module (the panel and
        // backend toggle the Arc).
        let flag = enable_bazaar_flips.clone();
        tokio::spawn(async move {
            loop {
                frikadellen_baf::bazaar_cleanup::BAZAAR_FLIPS_ON
                    .store(flag.load(Ordering::Relaxed), Ordering::Relaxed);
                sleep(Duration::from_secs(5)).await;
            }
        });
    }
    // Transient pause flag flipped by the web panel's Disconnect button.
    // When true the COFL WS event loop below drops incoming flips instead
    // of queueing them.  Cleared by the Connect button (or process restart).
    let flip_intake_paused = Arc::new(AtomicBool::new(false));
    let anonymize_webhook_name = Arc::new(AtomicBool::new(false));
    // Flip-intake diagnostics — records why incoming flips are dropped so the
    // panel and `/ping` can answer "why am I not getting flips?".
    let flip_diag = Arc::new(frikadellen_baf::state::FlipDiagnostics::new());

    // Break-on-demand requests from the web panel: rest-break duration in
    // minutes (0 = pick a random length from the humanization config range).
    // Consumed by the always-on break executor spawned near the humanization
    // scheduler, so an on-demand break works even with humanization disabled.
    let (rest_break_tx, mut rest_break_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
    // Hypixel's "SkyBlock is currently undergoing maintenance" notice, from the
    // chat handler to the maintenance executor, which takes the bot offline.
    let (maintenance_tx, mut maintenance_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    // Broadcast channel for chat messages → web panel clients.
    let (chat_tx, _chat_rx) = broadcast::channel::<String>(256);

    // Flip tracker: stores bought AH flips for profit reporting in webhooks.
    // Key = clean item_name (lowercase), value = (flip, actual_buy_price, purchase_time).
    // Bought-but-unsold flips are restored from disk: an item bought before a
    // humanization rest break still sells after it, and the sell time is measured
    // from the real purchase rather than from this process starting.
    let flip_tracker: FlipTrackerMap = Arc::new(Mutex::new(restore_flip_tracker(
        &flip_tracker_path,
        &ingame_name,
    )));

    // Flips received but not (yet) bought, by the same key: (flip, received at).
    // ItemPurchased moves the bought one into the tracker.
    let flip_offers: Arc<Mutex<HashMap<String, (Flip, Instant)>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // Coflnet connection ID — parsed from "Your connection id is XXXX" chat message.
    // Included in startup webhooks (matches TypeScript getCoflnetPremiumInfo().connectionId).
    let cofl_connection_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    // Coflnet premium info — parsed from "You have PremiumPlus until ..." writeToChat message.
    // Tuple: (tier, expires_str) e.g. ("Premium Plus", "2026-Feb-10 08:55 UTC").
    let cofl_premium: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));

    // Auto-detected COFL license index for the first account's IGN.
    // Populated at startup by requesting `/cofl licenses list <first_ign>` and
    // parsing the `N>` numbered index from the response.
    // 0 means no license detected.
    let detected_cofl_license = Arc::new(std::sync::atomic::AtomicU32::new(0));

    // Coflnet authentication flag — set to true when the COFL "Hello <IGN>"
    // message is received. Flip processing is blocked until this is true so the
    // bot does not attempt purchases before COFL auth is complete.
    let cofl_authenticated = Arc::new(AtomicBool::new(false));

    // Set once after auto-sending `/cofl license default <ign>` to prevent repeat attempts.
    // For single-account setups, skip license management entirely (not needed).
    let license_default_sent = Arc::new(AtomicBool::new(ingame_names.len() == 1));

    // Whether this account already has a valid (non-expired) COFL session. A
    // resumed/authenticated session does NOT trigger a sign-in link (and may not
    // re-send `loggedIn`), so the "sign into COFL first" gate below must only
    // block when there is NO valid session yet — otherwise a returning bot hangs
    // forever waiting for a sign-in that never happens.
    let had_valid_session = config
        .sessions
        .get(&ingame_name)
        .map(|s| s.expires >= chrono::Utc::now())
        .unwrap_or(false);

    // Get or generate session ID for Coflnet (matching TypeScript coflSessionManager.ts)
    let session_id = if let Some(session) = config.sessions.get(&ingame_name) {
        // Check if session is expired
        if session.expires < chrono::Utc::now() {
            // Session expired, generate new one
            info!(
                "Session expired for {}, generating new session ID",
                ingame_name
            );
            let new_id = uuid::Uuid::new_v4().to_string();
            let new_session = frikadellen_baf::config::types::CoflSession {
                id: new_id.clone(),
                expires: chrono::Utc::now() + chrono::Duration::days(180), // 180 days like TypeScript
            };
            config.sessions.insert(ingame_name.clone(), new_session);
            config_loader.save(&config)?;
            new_id
        } else {
            // Session still valid
            info!("Using existing session ID for {}", ingame_name);
            session.id.clone()
        }
    } else {
        // No session exists, create new one
        info!(
            "No session found for {}, generating new session ID",
            ingame_name
        );
        let new_id = uuid::Uuid::new_v4().to_string();
        let new_session = frikadellen_baf::config::types::CoflSession {
            id: new_id.clone(),
            expires: chrono::Utc::now() + chrono::Duration::days(180), // 180 days like TypeScript
        };
        config.sessions.insert(ingame_name.clone(), new_session);
        config_loader.save(&config)?;
        new_id
    };

    info!("Connecting to Coflnet WebSocket...");

    // Connect to Coflnet WebSocket
    let (ws_client, ws_rx_primary) = CoflWebSocket::connect(
        config.websocket_url.clone(),
        ingame_name.clone(),
        VERSION.to_string(),
        session_id.clone(),
    )
    .await?;

    info!("WebSocket connected successfully");

    // ── Multisocket ─────────────────────────────────────────────────────────
    // Merge the primary socket with any extra modsocket connections from
    // `multisocket_urls`. Auction flips from ALL sockets are deduped by UUID so
    // the first socket to deliver wins; later duplicates are dropped before
    // they reach the flip handler. Secondary sockets contribute ONLY auction
    // flips — chat, commands, auth and bazaar flips stay primary-only so
    // nothing else doubles up. With an empty `multisocket_urls` this is a
    // plain pass-through of the primary socket.
    // Latest account-status JSON pushed to finder feeds (never COFL) when
    // `finder_report_purse` is on, so the finder can size flips to this account
    // and avoid overfilling it. Populated by a task spawned once bot_client
    // exists; each finder-feed writer relays whatever is current. Declared out
    // here so it outlives the ws_rx setup block below and is visible when the
    // updater task is spawned later.
    let finder_status: std::sync::Arc<std::sync::Mutex<Option<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));

    let mut ws_rx = {
        use frikadellen_baf::websocket::CoflEvent;

        // Bounded FIFO of recently-seen flip UUIDs shared by all forwarders.
        type SeenFlips = std::sync::Mutex<(
            std::collections::HashSet<String>,
            std::collections::VecDeque<String>,
        )>;
        const SEEN_FLIPS_CAP: usize = 512;
        fn flip_already_seen(seen: &SeenFlips, uuid: &str) -> bool {
            let Ok(mut g) = seen.lock() else { return false };
            let (set, order) = &mut *g;
            if !set.insert(uuid.to_string()) {
                return true;
            }
            order.push_back(uuid.to_string());
            if order.len() > SEEN_FLIPS_CAP {
                if let Some(old) = order.pop_front() {
                    set.remove(&old);
                }
            }
            false
        }

        let (agg_tx, agg_rx) = tokio::sync::mpsc::unbounded_channel::<CoflEvent>();
        let seen: Arc<SeenFlips> = Arc::new(std::sync::Mutex::new((
            std::collections::HashSet::new(),
            std::collections::VecDeque::new(),
        )));

        // Primary: forward everything, deduping auction flips.
        {
            let agg_tx = agg_tx.clone();
            let seen = seen.clone();
            let mut rx = ws_rx_primary;
            tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    if let CoflEvent::AuctionFlip(ref f) = ev {
                        if let Some(u) = f.uuid.as_deref() {
                            // Before the dedupe: a Coflnet challenge correction
                            // is the same auction again, so it must be seen.
                            if is_challenge_correction(f, u) {
                                continue;
                            }
                            if flip_already_seen(&seen, u) {
                                debug!("[Multisocket] Duplicate flip {} (primary) — dropped", u);
                                continue;
                            }
                        }
                    }
                    if agg_tx.send(ev).is_err() {
                        break;
                    }
                }
            });
        }

        // Secondary sockets: auction flips only. Entries that are NOT Coflnet
        // modsockets (no "coflnet"/"/modsocket" in the URL) are treated as
        // baf-flip-finder feeds — so the private finder can simply be added to
        // `multisocket_urls` next to COFL (e.g. "ws://127.0.0.1:15101").
        let mut finder_feed_urls: Vec<String> = Vec::new();
        for url in config.multisocket_urls.clone() {
            let url_trim = url.trim().to_string();
            if url_trim.is_empty() || url_trim == config.websocket_url {
                continue;
            }
            if !url_trim.contains("coflnet") && !url_trim.contains("/modsocket") {
                finder_feed_urls.push(url_trim);
                continue;
            }
            match CoflWebSocket::connect(
                url_trim.clone(),
                ingame_name.clone(),
                VERSION.to_string(),
                session_id.clone(),
            )
            .await
            {
                Ok((_extra_client, mut rx)) => {
                    info!("[Multisocket] Connected extra COFL socket: {}", url_trim);
                    let agg_tx = agg_tx.clone();
                    let seen = seen.clone();
                    let url_log = url_trim.clone();
                    tokio::spawn(async move {
                        while let Some(ev) = rx.recv().await {
                            match ev {
                                CoflEvent::AuctionFlip(ref f) => {
                                    if let Some(u) = f.uuid.as_deref() {
                                        if is_challenge_correction(f, u) {
                                            continue;
                                        }
                                        if flip_already_seen(&seen, u) {
                                            debug!(
                                                "[Multisocket] Duplicate flip {} ({}) — dropped",
                                                u, url_log
                                            );
                                            continue;
                                        }
                                    }
                                    info!("[Multisocket] Flip won by {}", url_log);
                                    if agg_tx.send(ev).is_err() {
                                        break;
                                    }
                                }
                                // Auth is a SESSION property, not a socket property: all
                                // sockets share the global COFL_LOGGED_IN flag, and the
                                // swap-guards in note_authenticated_traffic / the loggedIn
                                // handler mean whichever socket observes auth FIRST is the
                                // only one that ever emits this event. If that socket is a
                                // secondary and the event died here, the primary never
                                // re-emits it and every COFL flip was dropped as
                                // "Coflnet is not authenticated yet" for the whole run —
                                // with the drop's own diagnostic line proving
                                // cofl_logged_in=true. Forward it so the main loop latches
                                // no matter which socket saw auth first.
                                CoflEvent::Authenticated => {
                                    let _ = agg_tx.send(ev);
                                }
                                // Everything else from secondary sockets is dropped.
                                _ => {}
                            }
                        }
                    });
                }
                Err(e) => {
                    warn!("[Multisocket] Failed to connect extra socket {}: {} — continuing without it", url_trim, e);
                }
            }
        }

        // ── baf-flip-finder feeds ────────────────────────────────────────
        // Our own finder pushes flips over a plain websocket the instant it
        // finds them. They enter the same pipeline as COFL flips (identical
        // Flip struct, same UUID dedupe — whichever source is first wins),
        // so purchasing, tracking, target-based listing and webhooks all
        // work unchanged. Auto-reconnects with backoff. Sources: non-COFL
        // `multisocket_urls` entries and/or the explicit `finder_ws_url`.
        if let Some(u) = config
            .finder_ws_url
            .clone()
            .filter(|u| !u.trim().is_empty())
        {
            if !finder_feed_urls.contains(&u) {
                finder_feed_urls.push(u);
            }
        }
        for finder_url in finder_feed_urls {
            let agg_tx = agg_tx.clone();
            let seen = seen.clone();
            let token = config.finder_ws_token.clone().unwrap_or_default();
            let finder_status = finder_status.clone();
            let report_purse = config.finder_report_purse;
            tokio::spawn(async move {
                use futures::{SinkExt, StreamExt};
                let mut backoff = 5u64;
                loop {
                    let full_url = if token.is_empty() {
                        finder_url.clone()
                    } else {
                        format!("{}?token={}", finder_url.trim_end_matches('/'), token)
                    };
                    match tokio_tungstenite::connect_async(&full_url).await {
                        Ok((stream, _)) => {
                            info!("[FinderWS] Connected to flip finder: {}", finder_url);
                            backoff = 5;
                            let (mut write, mut read) = stream.split();
                            // Push account status to the finder on a cadence (only
                            // what changed) so it can size flips to this account.
                            // Finder feeds only — this loop never runs on COFL.
                            let mut status_tick =
                                tokio::time::interval(std::time::Duration::from_secs(5));
                            let mut last_status_sent: Option<String> = None;
                            loop {
                                tokio::select! {
                                    _ = status_tick.tick(), if report_purse => {
                                        let cur = finder_status.lock().ok().and_then(|g| g.clone());
                                        if let Some(json) = cur {
                                            if last_status_sent.as_ref() != Some(&json) {
                                                if write.send(tokio_tungstenite::tungstenite::Message::Text(json.clone())).await.is_err() {
                                                    break;
                                                }
                                                last_status_sent = Some(json);
                                            }
                                        }
                                    }
                                    msg = read.next() => {
                                        let Some(msg) = msg else { break };
                                        let txt = match msg {
                                            Ok(tokio_tungstenite::tungstenite::Message::Text(t)) => t,
                                            Ok(tokio_tungstenite::tungstenite::Message::Close(_)) | Err(_) => break,
                                            _ => continue,
                                        };
                                        let received_at = Instant::now();
                                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else { continue };
                                        if v.get("type").and_then(|t| t.as_str()) != Some("flip") {
                                            continue;
                                        }
                                        let Some(f) = v.get("flip") else { continue };
                                        let uuid = f.get("uuid").and_then(|u| u.as_str()).map(String::from);
                                        let Some(u) = uuid.as_deref() else { continue };
                                        if flip_already_seen(&seen, u) {
                                            debug!("[FinderWS] Duplicate flip {} — dropped (COFL was first)", u);
                                            continue;
                                        }
                                        let flip = frikadellen_baf::types::Flip {
                                            item_name: f.get("itemName").and_then(|x| x.as_str()).unwrap_or("?").to_string(),
                                            starting_bid: f.get("price").and_then(|x| x.as_u64()).unwrap_or(0),
                                            target: f.get("target").and_then(|x| x.as_u64()).unwrap_or(0),
                                            finder: Some("BAF_FINDER".to_string()),
                                            profit_perc: f.get("roiPct").and_then(|x| x.as_f64()),
                                            purchase_at_ms: frikadellen_baf::types::purchase_at_from_json(f),
                                            uuid,
                                            list_at: f.get("listAt").and_then(|x| x.as_u64()),
                                            received_at: Some(received_at),
                                        };
                                        if flip.starting_bid == 0 || flip.target == 0 {
                                            continue;
                                        }
                                        info!(
                                            "[FinderWS] Flip: {} for {} (target {}, conf {})",
                                            flip.item_name,
                                            flip.starting_bid,
                                            flip.target,
                                            f.get("confidence").and_then(|x| x.as_f64()).unwrap_or(0.0)
                                        );
                                        if agg_tx.send(CoflEvent::AuctionFlip(flip)).is_err() {
                                            return;
                                        }
                                    }
                                }
                            }
                            warn!("[FinderWS] Disconnected — reconnecting...");
                        }
                        Err(e) => {
                            warn!("[FinderWS] Connect failed: {} (retry in {}s)", e, backoff);
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                    backoff = (backoff * 2).min(60);
                }
            });
        }

        agg_rx
    };

    // When multi-account is enabled, request the COFL licenses list at startup
    // searching by the current account's IGN so we get its global license index.
    // Delay slightly to let the WS authenticate first.
    if ingame_names.len() > 1 {
        let ws_license = ws_client.clone();
        let current_ign = ingame_name.clone();
        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
            let args = format!("list {}", current_ign);
            let data_json = serde_json::json!(args).to_string();
            let message = serde_json::json!({
                "type": "licenses",
                "data": data_json
            })
            .to_string();
            if let Err(e) = ws_license.send_message(&message).await {
                warn!("[LicenseDetect] Failed to request licenses list: {}", e);
            } else {
                info!(
                    "[LicenseDetect] Requested COFL licenses list for '{}'",
                    current_ign
                );
            }
        });
    }

    // Initialize bot client (not connected yet — web server starts first so
    // the chat GUI is available during Microsoft auth)
    let mut bot_client = BotClient::new();
    bot_client.set_auto_cookie_hours(config.auto_cookie);
    bot_client.bedtiming = config.bedtiming_enabled();
    bot_client.skip = config.skip_enabled();
    bot_client.bed_skip = config.bed_skip_enabled();
    bot_client.bed_spam_click_delay = config.bed_spam_click_delay;
    bot_client.bed_pre_click_ms = config.bed_pre_click_ms;
    bot_client.bazaar_order_cancel_minutes_per_million =
        config.bazaar_order_cancel_minutes_per_million;
    bot_client.bazaar_flips_paused = bazaar_flips_paused.clone();
    bot_client.enable_bazaar_flips = enable_bazaar_flips.clone();
    bot_client.set_command_queue(command_queue.clone());
    *bot_client.ingame_name.write() = ingame_name.clone();

    // Co-op claim guard: load the persisted "we listed this" history and arm the
    // option. The history is recorded regardless of the setting so switching it
    // on later has something to work with straight away.
    frikadellen_baf::auction_ownership::load_own_listings();
    frikadellen_baf::auction_ownership::set_enabled(config.only_claim_own_auctions);

    // Account-status reporter for the finder feeds. Every 5s it snapshots the
    // live purse, coins locked in active listings, free inventory slots and
    // active-auction count into `finder_status`; the finder-feed writers relay
    // it. Only runs when finder_report_purse is on, and it only reaches finder
    // sockets — the purse never goes to COFL. Skips ticks where the purse can't
    // be read yet (scoreboard not parsed) so a bogus 0 never looks "broke".
    if config.finder_report_purse {
        let bc = bot_client.clone();
        let status_holder = finder_status.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                tick.tick().await;
                let Some(purse) = bc.get_purse() else {
                    continue;
                };
                let (locked, auctions) = bc.active_listing_value_and_count();
                let inv_free = bc.empty_slot_count();
                // Backlog signals for the finder's congestion throttle: items sitting
                // in the 36-slot player inventory (bought but not yet listed) and
                // whether the AH is at its per-account slot cap. Together they mean
                // the AH can't drain what we're buying (see finder client_ineligibility).
                let inv_used = 36u8.saturating_sub(inv_free);
                let auction_at_limit = bc.is_auction_at_limit();
                let worth = purse.saturating_add(locked);
                let json = format!(
                    "{{\"type\":\"purse\",\"purse\":{},\"locked\":{},\"worth\":{},\"invFree\":{},\"auctions\":{},\"invUsed\":{},\"auctionAtLimit\":{}}}",
                    purse, locked, worth, inv_free, auctions, inv_used, auction_at_limit
                );
                if let Ok(mut g) = status_holder.lock() {
                    *g = Some(json);
                }
            }
        });
    }

    // Session fingerprint reporter. Costs no packets and no latency: it reads
    // the click counters and the purse every 5 minutes and logs one line, so a
    // session that dies can be compared with one that survives on numbers.
    // The bans in play are staff/boosting, not Watchdog, which means the
    // differentiator is the operating envelope (rate, duration, how far the
    // timing sits outside what a client can do), not one packet.
    {
        let bc = bot_client.clone();
        let started = std::time::Instant::now();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(300));
            tick.tick().await;
            loop {
                tick.tick().await;
                let (sent, under, suppressed) = frikadellen_baf::bot::click_fingerprint();
                let worth = bc
                    .get_purse()
                    .map(|p| p.saturating_add(bc.active_listing_value_and_count().0));
                info!(
                    "[Session] up {}m worth {} click sent={} under_tick={} suppressed={} clicks/min={}",
                    started.elapsed().as_secs() / 60,
                    worth.map(|w| w.to_string()).unwrap_or_else(|| "?".into()),
                    sent,
                    under,
                    suppressed,
                    sent / (started.elapsed().as_secs() / 60).max(1),
                );
            }
        });
    }

    // Earnings envelope sampler. Feeds the hourly gain curve (purse + coins
    // locked in active listings) every 5s, so the purchase gate in
    // `FlipHandler::handle_flip` and the periodic log have something to read.
    // The expensive SkyBlock punishment is the boosting ban plus profile wipe,
    // and it is settled from this curve, not from any packet. Only runs when
    // `BAF_MAX_GAIN_PER_HOUR` is set.
    if frikadellen_baf::state::earnings::ENVELOPE.enabled() {
        let bc = bot_client.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
            let mut last_log = std::time::Instant::now();
            loop {
                tick.tick().await;
                let Some(purse) = bc.get_purse() else {
                    continue;
                };
                let (locked, _auctions) = bc.active_listing_value_and_count();
                let worth = purse.saturating_add(locked);
                frikadellen_baf::state::earnings::ENVELOPE.record(worth);
                if last_log.elapsed() >= std::time::Duration::from_secs(300) {
                    last_log = std::time::Instant::now();
                    info!(
                        "[Envelope] worth {} — {}",
                        worth,
                        frikadellen_baf::state::earnings::ENVELOPE.summary()
                    );
                }
            }
        });
    }

    // Finder-PRIMARY purse relay. When the primary `websocket_url` IS the private
    // finder (not a COFL modsocket), the finder feed arrives through `ws_client`
    // and the `finder_feed_urls` loop above never runs — so nothing relays the
    // status JSON the reporter task writes into `finder_status`. Relay it over the
    // primary socket here on the same 5s cadence, deduped like the secondary path.
    // Without this, finder-only bots (websocket_url = ws://127.0.0.1:15101, empty
    // multisocket_urls) never report purse, so purse-adaptive / broke-mode routing
    // and the affordability + overflow guards get no data. Guarded on the primary
    // being a finder URL, so COFL-primary deployments (which relay via
    // finder_feed_urls) are unaffected and COFL never receives the purse.
    if config.finder_report_purse
        && !config.websocket_url.contains("coflnet")
        && !config.websocket_url.contains("/modsocket")
    {
        let ws_primary = ws_client.clone();
        let status_holder = finder_status.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
            let mut last_sent: Option<String> = None;
            loop {
                tick.tick().await;
                let cur = status_holder.lock().ok().and_then(|g| g.clone());
                if let Some(json) = cur {
                    if last_sent.as_ref() != Some(&json) {
                        if let Err(e) = ws_primary.send_message(&json).await {
                            warn!("[FinderWS] primary-socket purse relay failed: {}", e);
                        } else {
                            last_sent = Some(json);
                        }
                    }
                }
            }
        });
    }

    // Shared profit tracker for AH and Bazaar realized profits.
    // Restore persisted totals from disk so profit statistics survive rest breaks.
    let profit_tracker = {
        let tracker = Arc::new(frikadellen_baf::profit::ProfitTracker::new());
        let saved = load_profit_stats(&profit_path);
        // Profit is a SESSION total and must move in lockstep with uptime —
        // every "profit per hour" figure divides one by the other, so carrying
        // profit across a restart that zeroes uptime reports a wildly inflated
        // rate. Same rule as uptime: carry across a quick restart (crash, manual
        // relaunch) or a humanization rest break of any length; start at 0 on a
        // genuine cold start. Restoring unconditionally (the previous fix for
        // "profit resets every ~30 min") over-corrected into profit that never
        // resets at all. `saved_at == 0` is a pre-`saved_at` file: carry it
        // rather than wipe totals on upgrade.
        // A file from before the AH ledger holds the profit expected at purchase
        // and a BZ total that started at an unknown uptime: both start at 0.
        let carry_profit = !switched_account
            && saved
                .get(&ingame_name)
                .filter(|e| e.ah_from_ledger)
                .map(|e| {
                    e.saved_at == 0
                        || after_rest_break
                        || unix_now().saturating_sub(e.saved_at) <= MAX_SESSION_GAP_SECS
                })
                .unwrap_or(false);
        if !carry_profit {
            if let Some(e) = saved.get(&ingame_name) {
                if e.ah_total != 0 || e.bz_total != 0 {
                    info!(
                        "[Profit] New session for {} — starting profit at 0 (discarded {} AH / {} BZ from the previous session)",
                        ingame_name, e.ah_total, e.bz_total
                    );
                }
            }
        }
        // Unsold items are kept in any case; their sales count for the session
        // they are collected in.
        let ah_realised = frikadellen_baf::ah_ledger::begin_session(carry_profit);
        if ah_realised != 0 {
            tracker.set_ah_total(ah_realised);
            info!(
                "[Profit] Restored AH profit from disk: {} coins",
                ah_realised
            );
        }
        // Uptime can be carried over without the profit: rates then count from
        // here, not from the start of the uptime.
        tracker.set_period_start(
            saved
                .get(&ingame_name)
                .filter(|_| carry_profit)
                .map_or(previous_session_secs, |e| {
                    e.period_start_secs.min(previous_session_secs)
                }),
        );
        if let Some(entry) = saved.get(&ingame_name).filter(|_| carry_profit) {
            if entry.bz_total != 0 && entry.bz_from_ledger {
                tracker.set_bz_total(entry.bz_total);
                info!(
                    "[Profit] Restored BZ profit from disk: {} coins",
                    entry.bz_total
                );
            }
        }
        tracker
    };

    // Shared tracker for active bazaar orders (web panel + profit calculation).
    let bazaar_tracker = Arc::new(frikadellen_baf::bazaar_tracker::BazaarOrderTracker::new());

    // ── Central backend (baf-backend) gateway ───────────────────────────────
    // Dial out to the shared backend for remote control + profit tracking and
    // show the one-time Discord link code. A no-op when disabled/unconfigured.
    let backend_handle = if config.backend_enabled {
        // Already-owned (discord_id set in config) → no link needed; otherwise the
        // terminal re-prints the code so it isn't lost in the startup scroll.
        let already_linked = config.active_discord_id().is_some();
        // Only mint a link code when this instance is NOT yet linked. Sending a
        // fresh code on every startup of an already-linked bot makes the backend
        // register a brand-new pending/unlinked row per reconnect — that's what
        // produces the pile of duplicate `unlinked` rows for the same IGN. The
        // stable `instance_id` already identifies the bot across reconnects, so a
        // linked instance announces no code at all (`linkCode: null`).
        let link_code = if already_linked {
            String::new()
        } else {
            let raw = uuid::Uuid::new_v4().simple().to_string();
            raw[..6].to_uppercase()
        };
        let linked = Arc::new(AtomicBool::new(already_linked));
        let handle = frikadellen_baf::backend::spawn(frikadellen_baf::backend::BackendDeps {
            url: config.backend_url.clone(),
            instance_id: config.instance_id.clone().unwrap_or_default(),
            cofl_owner_id: None,
            ingame_names: ingame_names.clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            link_code: link_code.clone(),
            discord_id: config.active_discord_id().map(|s| s.to_string()),
            allowed_ids: config.backend_allowed_ids_list(),
            macro_paused: macro_paused.clone(),
            command_queue: command_queue.clone(),
            bot_client: bot_client.clone(),
            profit_tracker: profit_tracker.clone(),
            config_loader: config_loader.clone(),
            linked: linked.clone(),
            enable_ah_flips: enable_ah_flips.clone(),
            enable_bazaar_flips: enable_bazaar_flips.clone(),
        });
        if !already_linked {
            // Prominent boxed banner so the code stands out, then re-print it
            // periodically until the bot is linked.
            let chat_tx_link = chat_tx.clone();
            tokio::spawn(async move {
                let mut first = true;
                loop {
                    if linked.load(Ordering::Relaxed) {
                        break;
                    }
                    let banner = format!(
                        "§f[§4BAF§f]: §b╔══════════════════════════════════════╗\n\
                         §f[§4BAF§f]: §b║  §eDISCORD LINK CODE: §6§l{:<8}§r§b       ║\n\
                         §f[§4BAF§f]: §b║  §7Run §f/link {}§7 in Discord{}║\n\
                         §f[§4BAF§f]: §b╚══════════════════════════════════════╝",
                        link_code,
                        link_code,
                        " ".repeat(11usize.saturating_sub(link_code.len()))
                    );
                    print_mc_chat(&banner);
                    let _ = chat_tx_link.send(banner);
                    info!(
                        "[Backend] Discord link code: {} (run /link {} in Discord)",
                        link_code, link_code
                    );
                    // Re-show sooner the first time (right after startup scroll), then every 2 min.
                    let wait = if first { 20 } else { 120 };
                    first = false;
                    tokio::time::sleep(tokio::time::Duration::from_secs(wait)).await;
                }
            });
        }
        handle
    } else {
        frikadellen_baf::backend::BackendHandle::disabled()
    };

    // Occasional friendly "stay hydrated" reminder at a random 1min–2h interval.
    {
        let chat_tx_hydrate = chat_tx.clone();
        tokio::spawn(async move {
            use rand::Rng;
            const MESSAGES: [&str; 4] = [
                "§b💧 Stay hydrated — take a sip of water!",
                "§b💧 Hydration check: go drink some water 🚰",
                "§b💧 Quick reminder: water break! 💙",
                "§b💧 Don't forget to drink water while you flip.",
            ];
            loop {
                let secs = rand::rng().random_range(60..=7200);
                tokio::time::sleep(tokio::time::Duration::from_secs(secs)).await;
                let pick = MESSAGES[rand::rng().random_range(0..MESSAGES.len())];
                let msg = format!("§f[§4BAF§f]: {}", pick);
                print_mc_chat(&msg);
                let _ = chat_tx_hydrate.send(msg);
            }
        });
    }

    // Set once this run goes online, after any rest break.
    let online_since: Arc<std::sync::OnceLock<Instant>> = Arc::new(std::sync::OnceLock::new());

    // Start web control panel server BEFORE bot connect so the chat GUI
    // is available to show login links during Microsoft/Coflnet auth.
    {
        let web_state = WebSharedState {
            bot_client: bot_client.clone(),
            command_queue: command_queue.clone(),
            ws_client: ws_client.clone(),
            bazaar_flips_paused: bazaar_flips_paused.clone(),
            macro_paused: macro_paused.clone(),
            enable_ah_flips: enable_ah_flips.clone(),
            enable_bazaar_flips: enable_bazaar_flips.clone(),
            flip_intake_paused: flip_intake_paused.clone(),
            ingame_names: ingame_names.clone(),
            current_account_index,
            account_index_path: account_index_path.clone(),
            chat_tx: chat_tx.clone(),
            panel_port: config.web_gui_port,
            web_gui_password: std::sync::Arc::new(std::sync::RwLock::new(
                config.web_gui_password.clone(),
            )),
            web_tls_cert_path: config.web_tls_cert_path.clone(),
            web_tls_key_path: config.web_tls_key_path.clone(),
            player_uuid: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            started_at: online_since.clone(),
            previous_session_secs,
            hypixel_api_key: config.hypixel_api_key.clone(),
            detected_cofl_license: detected_cofl_license.clone(),
            profit_tracker: profit_tracker.clone(),
            anonymize_webhook_name: anonymize_webhook_name.clone(),
            bazaar_tracker: bazaar_tracker.clone(),
            config_loader: config_loader.clone(),
            flip_diag: flip_diag.clone(),
            rest_break_tx: rest_break_tx.clone(),
        };
        let web_port = config.web_gui_port;
        let web_bind = config.web_gui_bind.clone();
        tokio::spawn(async move {
            frikadellen_baf::web::start_web_server(web_state, &web_bind, web_port).await;
        });
    }

    // ── Wait out the remaining rest break ───────────────────────────────────
    // A rest break restarts the process with a break-until marker; on this
    // fresh start we wait out the remaining break BEFORE connecting to Hypixel
    // so the account is genuinely offline for the whole duration (rather than
    // lingering in-process where it could drift back into the lobby). The wait
    // sits AFTER the web panel startup so the panel stays reachable for the
    // whole break. The flip websocket may be up during the wait, but nothing
    // consumes its events yet — the backlog is drained below so no stale flip
    // from before the break is ever acted on.
    if let (true, Some(cap)) = (pending_maintenance, pending_break_secs) {
        let reason = wait_out_maintenance(cap).await;
        if let Some(url) = config.active_webhook_url() {
            frikadellen_baf::webhook::send_webhook_maintenance_over(&ingame_name, reason, url)
                .await;
        }
    } else if let Some(remaining) = pending_break_secs {
        info!(
            "[Humanization] Resuming rest break — staying offline for {:.1}m before connecting",
            remaining as f64 / 60.0
        );
        tokio::time::sleep(Duration::from_secs(remaining)).await;
        info!("[Humanization] Rest break over — connecting");
        if let Some(url) = config.active_webhook_url() {
            frikadellen_baf::webhook::send_webhook_rest_break_end(&ingame_name, url).await;
        }
    }

    let _ = online_since.set(Instant::now());

    // The break has been served in full: only now may the marker go.
    if pending_break_secs.is_some() {
        clear_rest_break_marker();
    }

    // Drop flips that piled up while the process was offline for a rest break.
    // Without this, hours of stale flips would sit in the unbounded event
    // queue and be evaluated the moment the event loop starts.
    if pending_break_secs.is_some() {
        let mut stale = 0usize;
        // Coflnet sends its region redirect about a second after a connect, so
        // it is in this backlog too. Dropping it kept every session that began
        // with a break on the entry host. The last one counts.
        let mut redirect: Option<String> = None;
        while let Ok(event) = ws_rx.try_recv() {
            stale += 1;
            if let frikadellen_baf::websocket::CoflEvent::Command(cmd) = &event {
                if let Some(target) = frikadellen_baf::websocket::cofl_connect_target(cmd) {
                    redirect = Some(target.to_string());
                }
            }
        }
        if let Some(url) = redirect {
            if ws_client.switch_region(&url).await {
                info!(
                    "[RegionSwitch] Following the redirect received during the break: {}",
                    url
                );
            }
        }
        if stale > 0 {
            info!(
                "[Humanization] Discarded {} flips that arrived during the rest break",
                stale
            );
        }
    }

    // Send "initialized" webhook notification (after any rest-break wait: the
    // bot only counts as initialized once it is actually coming up).
    if let Some(webhook_url) = config.active_webhook_url() {
        let url = webhook_url.to_string();
        let name = ingame_name.clone();
        let ah = config.enable_ah_flips;
        let bz = config.enable_bazaar_flips;
        // Connection ID and premium may not be available yet at startup (COFL sends them shortly
        // after WS connect), so we delay 3s to give COFL time to send those messages first.
        let conn_id_init = cofl_connection_id.clone();
        let premium_init = cofl_premium.clone();
        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;
            let conn_id = conn_id_init.lock().ok().and_then(|g| g.clone());
            let premium = premium_init.lock().ok().and_then(|g| g.clone());
            frikadellen_baf::webhook::send_webhook_initialized(
                &name,
                ah,
                bz,
                conn_id.as_deref(),
                premium.as_ref().map(|(t, e)| (t.as_str(), e.as_str())),
                &url,
            )
            .await;
        });
    }

    // If a VPS_SECRET environment variable is present, connect to the managed
    // hosting backend at wss://sky.coflnet.com/instances.  This allows the
    // SkyCofl backend to orchestrate instances running on this host.
    if let Some(vps_socket) = frikadellen_baf::vps::VpsSocket::from_env() {
        info!("[VPS] VPS_SECRET detected — starting managed hosting socket");
        tokio::spawn(async move {
            vps_socket.run().await;
        });
    }

    // Connect to Hypixel — Azalea will handle Microsoft OAuth (device-code URL
    // is printed to the terminal; the Coflnet auth link is sent via chat_tx and
    // appears in the web panel automatically).
    //
    // Retry with exponential backoff on auth failure.  Running without a
    // Minecraft connection is useless (no flips, no bazaar, nothing to do),
    // so after exhausting retries we restart the process to re-run the full
    // startup sequence (config reload, fresh WebSocket, etc.).
    // ── Sign into COFL FIRST, then Hypixel ──────────────────────────────────
    // The COFL sign-in link is printed the instant COFL sends it (see
    // CoflWebSocket::send_auth_prompt). Hold the Minecraft/Microsoft login here
    // until COFL reports the session authenticated, so a first-time user completes
    // COFL sign-in first and its link is never lost behind the Hypixel auth output.
    //
    // ONLY block when there is no valid session yet (`!had_valid_session`). A bot
    // that has run before resumes an authenticated session: COFL shows no sign-in
    // link and may never re-send `loggedIn`, so waiting on it would hang startup
    // forever. Those bots skip the wait entirely and go straight to Minecraft.
    //
    // Also skipped entirely in finder-only mode (`websocket_url` points at our own
    // baf-flip-finder rather than Coflnet). There is no COFL in that setup: nothing
    // sends a sign-in link and nothing ever sends `loggedIn`, so this wait could
    // only ever burn the full timeout while telling the user to open a link that
    // was never printed. Own-finder flips already bypass the COFL auth gate when
    // buying, so nothing downstream needs this either.
    //
    // Also skipped on managed VPS instances and when console input is disabled; a
    // generous timeout means even a first-time user can never hang startup.
    {
        let is_vps = std::env::var("VPS_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .is_some();
        if !is_vps
            && !ws_client.is_finder()
            && config.enable_console_input
            && !had_valid_session
            && !frikadellen_baf::websocket::COFL_LOGGED_IN.load(Ordering::Relaxed)
        {
            info!("Waiting for COFL sign-in before starting Minecraft login...");
            // COFL pushes the authmod link only for a session id it considers
            // unauthenticated; on every other path nothing is ever printed and the
            // old "link above" wording pointed at empty terminal. `conId` in that
            // link IS the `SId` we generated and sent on connect, so build and show
            // it ourselves whenever COFL hasn't already shown one.
            let baf_msg = if frikadellen_baf::websocket::COFL_AUTH_LINK_SHOWN
                .load(Ordering::Relaxed)
            {
                "§f[§4BAF§f]: §eSign into COFL first (link above). Minecraft login starts once COFL is authenticated.".to_string()
            } else {
                format!(
                    "§f[§4BAF§f]: §eSign into COFL first — open: §f{}\n\
                     §f[§4BAF§f]: §eMinecraft login starts once COFL is authenticated.",
                    frikadellen_baf::websocket::cofl_auth_url(&session_id)
                )
            };
            print_mc_chat(&baf_msg);
            let _ = chat_tx.send(baf_msg);

            const COFL_SIGNIN_TIMEOUT: Duration = Duration::from_secs(300);
            let started = Instant::now();
            let mut last_reminder = Instant::now();
            while !frikadellen_baf::websocket::COFL_LOGGED_IN.load(Ordering::Relaxed) {
                if started.elapsed() >= COFL_SIGNIN_TIMEOUT {
                    warn!(
                        "COFL sign-in not confirmed within {}s — continuing to Minecraft login anyway (buying stays disabled until COFL authenticates)",
                        COFL_SIGNIN_TIMEOUT.as_secs()
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                if last_reminder.elapsed() >= Duration::from_secs(20) {
                    let m = format!(
                        "§f[§4BAF§f]: §eStill waiting for COFL sign-in — open §f{}§e and log in.",
                        frikadellen_baf::websocket::cofl_auth_url(&session_id)
                    );
                    print_mc_chat(&m);
                    let _ = chat_tx.send(m);
                    last_reminder = Instant::now();
                }
            }
            if frikadellen_baf::websocket::COFL_LOGGED_IN.load(Ordering::Relaxed) {
                info!("COFL authenticated — proceeding to Minecraft login");
            }
        }
    }

    info!("Initializing Minecraft bot...");
    info!("Authenticating with Microsoft account...");
    info!("A browser window will open for you to log in");
    {
        const AUTH_MAX_RETRIES: u32 = 3;
        const AUTH_INITIAL_BACKOFF_SECS: u64 = 10;

        let mut last_err: Option<String> = None;
        for attempt in 1..=AUTH_MAX_RETRIES {
            match bot_client
                .connect(ingame_name.clone(), Some(ws_client.clone()))
                .await
            {
                Ok(_) => {
                    info!("Bot connection initiated successfully");
                    last_err = None;
                    break;
                }
                Err(e) => {
                    let backoff =
                        AUTH_INITIAL_BACKOFF_SECS.saturating_mul(1u64 << (attempt - 1).min(5)); // 10s, 20s, 40s for 3 retries; .min(5) caps shift for safety
                    warn!(
                        "Failed to connect bot (attempt {}/{}): {} — retrying in {}s",
                        attempt, AUTH_MAX_RETRIES, e, backoff
                    );
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §cAuth failed (attempt {}/{}): {} — retrying in {}s",
                        attempt, AUTH_MAX_RETRIES, e, backoff
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx.send(baf_msg);
                    last_err = Some(format!("{}", e));
                    // Notify via Discord webhook so the user knows auth is failing
                    if let Some(webhook_url) = config.active_webhook_url() {
                        let err_str = format!("{}", e);
                        frikadellen_baf::webhook::send_webhook_auth_failed(
                            &ingame_name,
                            attempt,
                            AUTH_MAX_RETRIES,
                            &err_str,
                            config.active_discord_id(),
                            webhook_url,
                        )
                        .await;
                    }
                    tokio::time::sleep(Duration::from_secs(backoff)).await;
                }
            }
        }
        if let Some(err) = last_err {
            error!(
                "All {} auth attempts failed (last error: {}) — restarting process",
                AUTH_MAX_RETRIES, err
            );
            // Send final "all attempts failed" webhook before restarting
            if let Some(webhook_url) = config.active_webhook_url() {
                frikadellen_baf::webhook::send_webhook_auth_failed(
                    &ingame_name,
                    AUTH_MAX_RETRIES,
                    AUTH_MAX_RETRIES,
                    &err,
                    config.active_discord_id(),
                    webhook_url,
                )
                .await;
            }
            let baf_msg = format!(
                "§f[§4BAF§f]: §cAll {} auth attempts failed — restarting...",
                AUTH_MAX_RETRIES
            );
            print_mc_chat(&baf_msg);
            let _ = chat_tx.send(baf_msg);
            // Short delay so the message is visible before restart.
            tokio::time::sleep(Duration::from_secs(2)).await;
            restart_process();
        }
    }

    // Spawn bot event handler
    let bot_client_clone = bot_client.clone();
    let ws_client_for_events = ws_client.clone();
    let config_for_events = config.clone();
    let command_queue_clone = command_queue.clone();
    let ingame_name_for_events = ingame_name.clone();
    let flip_tracker_events = flip_tracker.clone();
    let flip_offers_events = flip_offers.clone();
    let cofl_connection_id_events = cofl_connection_id.clone();
    let cofl_premium_events = cofl_premium.clone();
    let chat_tx_events = chat_tx.clone();
    let maintenance_tx_events = maintenance_tx.clone();
    let enable_bazaar_flips_events = enable_bazaar_flips.clone();
    let enable_ah_flips_events = enable_ah_flips.clone();
    let profit_tracker_events = profit_tracker.clone();
    let bazaar_tracker_events = bazaar_tracker.clone();
    let backend_handle_events = backend_handle.clone();
    // Tracks when the last AH auction was listed; the idle-inventory timer uses
    // this to detect 30-minute stalls and force `/cofl sellinventory`.
    let last_auction_listed_at: Arc<Mutex<Instant>> = Arc::new(Mutex::new(Instant::now()));
    let last_auction_listed_at_events = last_auction_listed_at.clone();
    let session_start = std::time::Instant::now();
    let prev_secs_events = previous_session_secs;
    tokio::spawn(async move {
        // Rate-limiting for presence notifications so a repeated Hypixel line or
        // a chat flood can't spam the webhook: per-visitor cooldown for island
        // visits, and a single global cooldown between name-mention pings.
        let mut last_visitor_ping: std::collections::HashMap<String, std::time::Instant> =
            std::collections::HashMap::new();
        let mut last_mention_ping: Option<std::time::Instant> = None;
        const VISITOR_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);
        const MENTION_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(10);
        // Stacked-listing refusals: the finder/COFL keep re-instructing the same
        // stacked slot, so chat gets one warning per item per 15 minutes while
        // the bot log records every refusal.
        let mut last_stacked_warn: std::collections::HashMap<String, std::time::Instant> =
            std::collections::HashMap::new();
        const STACKED_WARN_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(900);
        while let Some(event) = bot_client_clone.next_event().await {
            match event {
                frikadellen_baf::bot::BotEvent::Login => {
                    info!("✓ Bot logged into Minecraft successfully");
                }
                frikadellen_baf::bot::BotEvent::Spawn => {
                    info!("✓ Bot spawned in world and ready");
                    mark_activity();
                }
                frikadellen_baf::bot::BotEvent::ChatMessage(msg) => {
                    // Print Minecraft chat with color codes converted to ANSI
                    print_mc_chat(&msg);
                    // Broadcast to web panel clients
                    let _ = chat_tx_events.send(msg.clone());

                    // Parse Coflnet profit response:
                    // "According to our data <ign> made <amount> in the last <days> days across <N> auctions"
                    let clean = frikadellen_baf::utils::remove_minecraft_colors(&msg);

                    // Bazaar ledger: exact cost basis and realised profit from
                    // Hypixel's claim / instasell lines. Runs before the
                    // BazaarOrderCollected event for the same claim (~0.2 s later).
                    if let Some(ev) = frikadellen_baf::bazaar_ledger::observe_chat_line(&clean) {
                        report_ledger_event(
                            &ev,
                            &profit_tracker_events,
                            &chat_tx_events,
                            config_for_events.active_bazaar_webhook_url().is_some(),
                            || bot_client_clone.get_purse(),
                        );
                    }

                    // AH ledger: realised profit when a sale is collected.
                    if let Some(sale) = frikadellen_baf::ah_ledger::observe_chat_line(&clean) {
                        report_ah_collect(&sale, &profit_tracker_events, &chat_tx_events);
                    }

                    // A claimed flip is listed when Coflnet next reads the
                    // inventory. If that was just before the claim, the next
                    // read is 3-7 min away: ask for one, unless Coflnet asks to
                    // list the item by itself first.
                    if let Some(item) = frikadellen_baf::listing_guard::claimed_item(&clean) {
                        if enable_ah_flips_events.load(Ordering::Relaxed) {
                            let item = item.to_string();
                            let claimed_at = Instant::now();
                            let ws = ws_client_for_events.clone();
                            let bot = bot_client_clone.clone();
                            tokio::spawn(async move {
                                sleep(frikadellen_baf::listing_guard::CLAIM_LISTING_GRACE).await;
                                if !frikadellen_baf::listing_guard::needs_listing_request(
                                    &item, claimed_at,
                                ) {
                                    return;
                                }
                                let Some(inv_json) = bot.get_cached_inventory_json() else {
                                    return;
                                };
                                let upload_msg = serde_json::json!({
                                    "type": "uploadInventory",
                                    "data": inv_json
                                })
                                .to_string();
                                let _ = ws.send_message(&upload_msg).await;
                                // Let COFL ingest the uploaded inventory first.
                                sleep(Duration::from_millis(600)).await;
                                let msg = serde_json::json!({
                                    "type": "sellinventory",
                                    "data": serde_json::to_string("").unwrap_or_default()
                                })
                                .to_string();
                                match ws.send_message(&msg).await {
                                    Ok(_) => info!(
                                        "[SellInventory] No createAuction for claimed \"{}\" yet — requested sellinventory",
                                        item
                                    ),
                                    Err(e) => warn!(
                                        "[SellInventory] Failed to request sellinventory after a claim: {}",
                                        e
                                    ),
                                }
                            });
                        }
                    }

                    // Ban / security notice that arrived as a chat line (not a
                    // disconnect). Terminate the process exactly like the
                    // Disconnected ban path so a banned account stops immediately
                    // instead of idling until the next reconnect or manual kill.
                    if is_ban_chat(&clean) {
                        // Only the NOTIFICATION is gated (stale bans, and bans
                        // already reported for this account). The exit below is
                        // not: a banned account stops either way.
                        if frikadellen_baf::webhook::should_notify_ban(
                            &ingame_name_for_events,
                            &clean,
                        ) {
                            error!("Ban detected in chat: {} (sending webhook and terminating process)", clean);
                            if let Some(webhook_url) = config_for_events.active_webhook_url() {
                                frikadellen_baf::webhook::send_webhook_banned(
                                    &ingame_name_for_events,
                                    &clean,
                                    config_for_events.active_discord_id(),
                                    webhook_url,
                                )
                                .await;
                            }
                            frikadellen_baf::webhook::send_webhook_banned_public(&clean).await;
                        } else {
                            error!("Ban detected in chat: {} (notification suppressed, terminating process)", clean);
                        }
                        frikadellen_baf::logging::exit_process(1);
                    }

                    // SkyBlock maintenance. While Hypixel has SkyBlock closed, a
                    // join attempt is answered with "SkyBlock is currently
                    // undergoing maintenance, find out more at
                    // https://status.hypixel.net". Players chatting about it in
                    // the lobby do not count. The flag pauses the island and stall
                    // guards at once; the executor then takes the bot fully
                    // offline and the next start waits on the status page, instead
                    // of re-sending /play sb every few minutes for hours.
                    if frikadellen_baf::hypixel_status::is_maintenance_notice(&clean)
                        && note_maintenance()
                    {
                        warn!("[Maintenance] Hypixel says SkyBlock is under maintenance — going offline until it is back");
                        let baf_msg = "§f[§4BAF§f]: §eSkyBlock is under maintenance — going offline until it's back up".to_string();
                        print_mc_chat(&baf_msg);
                        let _ = chat_tx_events.send(baf_msg);
                        let _ = maintenance_tx_events.send(());
                    }

                    // Friend-island visit refused. After we click the "Visit
                    // player island" ender-eye, a friend who has guest visits
                    // disabled answers with "Couldn't warp you!" /
                    // "This island doesn't allow everyone to guest!". Only react
                    // when we actually attempted a visit recently (so an
                    // unrelated warp failure can't disable the feature), and only
                    // while it's still active. Fall back to our own island for the
                    // rest of the session and notify.
                    if let Some(friend) = frikadellen_baf::visitfriend::active_friend() {
                        // Only react to a warp failure that follows a visit WE
                        // initiated in the last 20s, so an unrelated
                        // "Couldn't warp you!" can't disable the feature.
                        let is_visit_refusal = frikadellen_baf::visitfriend::recently_attempted(20)
                            && (clean.contains("doesn't allow everyone to guest")
                                || clean.contains("Couldn't warp you"));
                        if is_visit_refusal {
                            warn!(
                                "[VisitFriend] {}'s island refused the bot — falling back to our own island for this session",
                                friend
                            );
                            frikadellen_baf::visitfriend::disable_for_session();
                            let baf_msg = format!(
                                "§f[§4BAF§f]: §e{}'s island isn't open to visitors — flipping on our own island this session",
                                friend
                            );
                            print_mc_chat(&baf_msg);
                            let _ = chat_tx_events.send(baf_msg);
                            if let Some(webhook_url) = config_for_events.active_webhook_url() {
                                frikadellen_baf::webhook::send_webhook_visit_refused(
                                    &ingame_name_for_events,
                                    &friend,
                                    webhook_url,
                                )
                                .await;
                            }
                            // Head to our own island now.
                            command_queue_clone.enqueue(
                                frikadellen_baf::types::CommandType::GoToIsland,
                                frikadellen_baf::types::CommandPriority::High,
                                false,
                            );
                        }
                    }

                    if let Some(profit) = parse_cofl_profit_response(&clean) {
                        // Coflnet's own total, for its own time window. The
                        // session total is the AH ledger's realised profit, so
                        // this is kept alongside it as a cross-check in the
                        // periodic profit summary webhook.
                        profit_tracker_events.set_realized_ah_total(profit);
                        tracing::info!(
                            "[CoflProfit] Realized AH total from Coflnet: {} coins",
                            profit
                        );
                    }

                    // `/cofl bz h` total, logged only: the session BZ total is
                    // the bazaar ledger's realised profit (report_ledger_event).
                    if let Some(bz_profit) = parse_cofl_bz_h_total_profit(&clean) {
                        tracing::info!(
                            "[CoflBzH] Coflnet BZ total from /cofl bz h: {} coins (not used for the session total)",
                            bz_profit
                        );
                    }

                    // Detect bazaar daily sell value limit
                    if clean.contains("You reached the daily limit") && clean.contains("bazaar") {
                        warn!("[Bazaar] Daily sell value limit reached — disabling bazaar flips until 0:00 UTC");
                        // Send webhook notification
                        if let Some(webhook_url) = config_for_events.active_bazaar_webhook_url() {
                            let url = webhook_url.to_string();
                            let name = ingame_name_for_events.clone();
                            tokio::spawn(async move {
                                frikadellen_baf::webhook::send_webhook_bazaar_daily_limit(
                                    &name, &url,
                                )
                                .await;
                            });
                        }
                        // Schedule auto-clear of daily limit flag at next 0:00 UTC
                        let bot_for_reset = bot_client_clone.clone();
                        let chat_tx_dl = chat_tx_events.clone();
                        tokio::spawn(async move {
                            let midnight = frikadellen_baf::webhook::next_utc_midnight_unix();
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            let secs_until_midnight = midnight.saturating_sub(now);
                            tracing::info!(
                                "[Bazaar] Scheduling daily-limit reset in {}s (0:00 UTC)",
                                secs_until_midnight
                            );
                            tokio::time::sleep(tokio::time::Duration::from_secs(
                                secs_until_midnight + DAILY_LIMIT_RESET_BUFFER_SECS,
                            ))
                            .await;
                            bot_for_reset.clear_bazaar_daily_limit();
                            let reset_msg =
                                "§f[§4BAF§f]: §aBazaar daily limit reset — flips re-enabled"
                                    .to_string();
                            frikadellen_baf::logging::print_mc_chat(&reset_msg);
                            let _ = chat_tx_dl.send(reset_msg);
                            tracing::info!("[Bazaar] Daily limit reset — bazaar flips re-enabled");
                        });
                        let baf_msg = "§f[§4BAF§f]: §c⚠ Bazaar daily sell limit reached — flips disabled until 0:00 UTC".to_string();
                        frikadellen_baf::logging::print_mc_chat(&baf_msg);
                        let _ = chat_tx_events.send(baf_msg);
                    }

                    // ── Presence notifications (island visitors / name mentions) ──
                    // Someone visiting the bot's island: "[RANK] Name is visiting your island!"
                    if config_for_events.notify_island_visitors {
                        if let Some(visitor) = parse_island_visitor(&clean) {
                            let now = std::time::Instant::now();
                            let fresh = last_visitor_ping
                                .get(&visitor)
                                .map(|t| now.duration_since(*t) >= VISITOR_COOLDOWN)
                                .unwrap_or(true);
                            if fresh {
                                last_visitor_ping.insert(visitor.clone(), now);
                                info!("[Presence] {} is visiting the island", visitor);
                                if let Some(webhook_url) = config_for_events.active_webhook_url() {
                                    let url = webhook_url.to_string();
                                    let name = ingame_name_for_events.clone();
                                    let did = config_for_events
                                        .active_discord_id()
                                        .map(|s| s.to_string());
                                    tokio::spawn(async move {
                                        frikadellen_baf::webhook::send_webhook_island_visitor(
                                            &name,
                                            &visitor,
                                            did.as_deref(),
                                            &url,
                                        )
                                        .await;
                                    });
                                }
                            }
                        }
                    }

                    // Bot's own Minecraft name mentioned by another player in chat.
                    if config_for_events.notify_name_mentions {
                        if let Some(line) = parse_name_mention(&clean, &ingame_name_for_events) {
                            let now = std::time::Instant::now();
                            let fresh = last_mention_ping
                                .map(|t| now.duration_since(t) >= MENTION_COOLDOWN)
                                .unwrap_or(true);
                            if fresh {
                                last_mention_ping = Some(now);
                                info!("[Presence] Name mentioned in chat: {}", line);
                                if let Some(webhook_url) = config_for_events.active_webhook_url() {
                                    let url = webhook_url.to_string();
                                    let name = ingame_name_for_events.clone();
                                    let did = config_for_events
                                        .active_discord_id()
                                        .map(|s| s.to_string());
                                    tokio::spawn(async move {
                                        frikadellen_baf::webhook::send_webhook_name_mention(
                                            &name,
                                            &line,
                                            did.as_deref(),
                                            &url,
                                        )
                                        .await;
                                    });
                                }
                            }
                        }
                    }
                }
                frikadellen_baf::bot::BotEvent::WindowOpen(id, window_type, title) => {
                    debug!(
                        "Window opened: {} (ID: {}, Type: {})",
                        title, id, window_type
                    );
                    // Heartbeat for the stall guard: an opening GUI window is the
                    // clearest proof the game connection is alive and working.
                    mark_activity();

                    // When the "Bazaar Orders" or "Co-op Bazaar Orders" window
                    // opens, send the full window NBT data to COFL so bazaar
                    // order state stays in sync with the SkyCofl backend.
                    let title_lower = title.to_lowercase();
                    if title_lower.contains("bazaar orders")
                        || title_lower.contains("co-op bazaar orders")
                    {
                        let ws_upload = ws_client_for_events.clone();
                        let bot_upload = bot_client_clone.clone();
                        tokio::spawn(async move {
                            // Wait for ContainerSetContent to populate all slots.
                            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                            if let Some(window_json) = bot_upload.get_cached_window_json() {
                                // Verify the cached window is still the Bazaar Orders window.
                                // The macro may have clicked an order which opens "Order Options",
                                // overwriting the cached window JSON. Only upload if the title
                                // still matches "Bazaar Orders" (not "Order Options" or other windows).
                                let is_bazaar_orders =
                                    serde_json::from_str::<serde_json::Value>(&window_json)
                                        .ok()
                                        .and_then(|v| {
                                            v.get("title")
                                                .and_then(|t| t.as_str())
                                                .map(|s| s.to_lowercase())
                                        })
                                        .map(|t| t.contains("bazaar orders"))
                                        .unwrap_or(false);

                                if !is_bazaar_orders {
                                    tracing::debug!("[UploadBazaarOrders] Skipping upload — window changed from Bazaar Orders");
                                    return;
                                }

                                let msg = serde_json::json!({
                                    "type": "UploadBazaarOrders",
                                    "data": window_json
                                })
                                .to_string();
                                if let Err(e) = ws_upload.send_message(&msg).await {
                                    tracing::warn!("[UploadBazaarOrders] Failed to send bazaar window data: {}", e);
                                } else {
                                    tracing::info!(
                                        "[UploadBazaarOrders] Sent bazaar window data to COFL"
                                    );
                                }
                            } else {
                                tracing::debug!(
                                    "[UploadBazaarOrders] No cached window JSON available"
                                );
                            }
                        });
                    }
                }
                frikadellen_baf::bot::BotEvent::WindowClose => {
                    debug!("Window closed");
                    mark_activity();
                }
                frikadellen_baf::bot::BotEvent::Disconnected(reason) => {
                    warn!("Bot disconnected: {}", reason);
                    if is_ban_disconnect(&reason) {
                        // Only the NOTIFICATION is gated (stale bans, and bans
                        // already reported for this account). The exit below is
                        // not: a banned account stops either way.
                        if frikadellen_baf::webhook::should_notify_ban(
                            &ingame_name_for_events,
                            &reason,
                        ) {
                            error!("Ban detected — sending webhook and terminating process");
                            if let Some(webhook_url) = config_for_events.active_webhook_url() {
                                frikadellen_baf::webhook::send_webhook_banned(
                                    &ingame_name_for_events,
                                    &reason,
                                    config_for_events.active_discord_id(),
                                    webhook_url,
                                )
                                .await;
                            }
                            frikadellen_baf::webhook::send_webhook_banned_public(&reason).await;
                        } else {
                            error!("Ban detected (notification suppressed) — terminating process");
                        }
                        // Terminate immediately so we don't reconnect and re-send the webhook
                        frikadellen_baf::logging::exit_process(1);
                    }
                }
                frikadellen_baf::bot::BotEvent::Kicked(reason) => {
                    warn!("Bot kicked: {}", reason);
                }
                frikadellen_baf::bot::BotEvent::NoCookieDetected => {
                    error!("No booster cookie detected — sending webhook and terminating process");
                    if let Some(webhook_url) = config_for_events.active_webhook_url() {
                        frikadellen_baf::webhook::send_webhook_no_cookie(
                            &ingame_name_for_events,
                            config_for_events.active_discord_id(),
                            webhook_url,
                        )
                        .await;
                    }
                    let baf_msg = "§f[§4BAF§f]: §c⚠ No booster cookie — please log in manually and buy one, then start the bot again.".to_string();
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_events.send(baf_msg);
                    // Terminate — the bot can't flip without a cookie
                    frikadellen_baf::logging::exit_process(1);
                }
                frikadellen_baf::bot::BotEvent::StartupComplete { orders_cancelled } => {
                    info!("[Startup] Startup complete - bot is ready to flip! ({} order(s) cancelled)", orders_cancelled);
                    mark_activity();
                    // Clear the bazaar order tracker for a clean slate ONLY when the
                    // startup ManageOrders cycle actually cancelled all in-game orders
                    // (i.e. bazaar flips are enabled).  When bazaar flips are disabled
                    // the startup pass is skipped entirely and the user's open orders
                    // are still in-game — clearing the tracker would wrongly empty the
                    // web panel, so we keep whatever the tracker already holds.
                    // (The startup pass can be deferred by the AH flip window and cancel nothing.)
                    if enable_bazaar_flips_events.load(Ordering::Relaxed) && orders_cancelled > 0 {
                        let removed = bazaar_tracker_events.clear_all_orders();
                        if removed > 0 {
                            info!(
                                "[Startup] Cleared {} stale order(s) from bazaar tracker",
                                removed
                            );
                        }
                    }
                    // Also clear the auction slot blocked flag on startup
                    bot_client_clone.clear_auction_slot_blocked();
                    frikadellen_baf::bazaar_cleanup::IN_GAME.store(true, Ordering::Relaxed);
                    // Never more than 2 bazaar stacks in the inventory (spawned once).
                    {
                        static WATCH_STARTED: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !frikadellen_baf::bazaar_cleanup::INSTASELL_LEFTOVERS
                            .load(Ordering::Relaxed)
                            && !WATCH_STARTED.swap(true, Ordering::Relaxed)
                        {
                            // Default: list leftovers as sell offers (no instasell).
                            let queue = command_queue_clone.clone();
                            let bot_inv = bot_client_clone.clone();
                            let bot_idle = bot_client_clone.clone();
                            let bot_win = bot_client_clone.clone();
                            let tracker = bazaar_tracker_events.clone();
                            tokio::spawn(frikadellen_baf::bazaar_cleanup::inventory_lister(
                                queue,
                                move || bot_inv.get_cached_inventory_json(),
                                move || {
                                    bot_idle.state().allows_commands()
                                        && !bot_idle.is_startup_in_progress()
                                },
                                move || bot_win.bazaar_flips_paused.load(Ordering::Relaxed),
                                move || {
                                    let tracked =
                                        frikadellen_baf::bazaar_tracker::BAZAAR_ORDER_LIMIT
                                            .load(Ordering::Relaxed)
                                            .saturating_sub(tracker.order_count());
                                    frikadellen_baf::bazaar_sell_hold::free_slots()
                                        .map_or(tracked, |f| f.min(tracked))
                                },
                            ));
                        } else if frikadellen_baf::bazaar_cleanup::INSTASELL_LEFTOVERS
                            .load(Ordering::Relaxed)
                            && !WATCH_STARTED.swap(true, Ordering::Relaxed)
                        {
                            let queue = command_queue_clone.clone();
                            let bot_inv = bot_client_clone.clone();
                            let bot_idle = bot_client_clone.clone();
                            tokio::spawn(frikadellen_baf::bazaar_cleanup::inventory_watch(
                                queue,
                                move || bot_inv.get_cached_inventory_json(),
                                move || {
                                    bot_idle.state().allows_commands()
                                        && !bot_idle.is_startup_in_progress()
                                },
                            ));
                        }
                    }
                    // Sell offers that wait for a free order slot or for the
                    // rest of their lot (spawned once).
                    {
                        static HOLD_STARTED: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !HOLD_STARTED.swap(true, Ordering::Relaxed) {
                            let bot_inv = bot_client_clone.clone();
                            let bot_off = bot_client_clone.clone();
                            let bot_room = bot_client_clone.clone();
                            tokio::spawn(frikadellen_baf::bazaar_sell_hold::release_loop(
                                command_queue_clone.clone(),
                                bazaar_tracker_events.clone(),
                                move || bot_inv.get_cached_inventory_json(),
                                move || {
                                    bot_off.bazaar_flips_paused.load(Ordering::Relaxed)
                                        || !bot_off.state().allows_commands()
                                        || bot_off.is_startup_in_progress()
                                        || bot_off.is_bazaar_daily_limit()
                                        || frikadellen_baf::stealth::micro_pause_active()
                                },
                                move || bazaar_sells_need_room(&bot_room),
                            ));
                        }
                    }
                    // Login bazaar cleanup (armed by the startup workflow).
                    if frikadellen_baf::bazaar_cleanup::is_active() {
                        let queue = command_queue_clone.clone();
                        let tracker = bazaar_tracker_events.clone();
                        let bot_inv = bot_client_clone.clone();
                        let chat = chat_tx_events.clone();
                        tokio::spawn(async move {
                            frikadellen_baf::bazaar_cleanup::run(
                                queue,
                                tracker,
                                move || bot_inv.get_cached_inventory_json(),
                                move |msg: String| {
                                    print_mc_chat(&msg);
                                    let _ = chat.send(msg);
                                },
                            )
                            .await;
                        });
                    }
                    // Upload scoreboard to COFL (with real data matching TypeScript runStartupWorkflow)
                    {
                        let scoreboard_lines = bot_client_clone.get_scoreboard_lines();
                        let ws = ws_client_for_events.clone();
                        tokio::spawn(async move {
                            let data_json = serde_json::to_string(&scoreboard_lines)
                                .unwrap_or_else(|_| "[]".to_string());
                            let scoreboard_msg =
                                serde_json::json!({"type": "uploadScoreboard", "data": data_json})
                                    .to_string();
                            let tab_msg =
                                serde_json::json!({"type": "uploadTab", "data": "[]"}).to_string();
                            debug!(
                                "[Startup] Sending uploadScoreboard to COFL: {:?}",
                                scoreboard_lines
                            );
                            let _ = ws.send_message(&scoreboard_msg).await;
                            debug!("[Startup] Sending uploadTab to COFL (empty)");
                            let _ = ws.send_message(&tab_msg).await;
                            debug!(
                                "[Startup] Uploaded scoreboard ({} lines)",
                                scoreboard_lines.len()
                            );
                        });
                    }
                    // COFL now automatically sends bazaar flip recommendations based
                    // on user settings — no need to request them manually.
                    // Send /cofl set maxitemsininventory once on startup so the
                    // inventory does not fill up with items the user cannot remove.
                    {
                        let ws = ws_client_for_events.clone();
                        let max_items = config_for_events.max_items_in_inventory;
                        let list_hours = config_for_events.auction_duration_hours;
                        tokio::spawn(async move {
                            // Small delay to let the socket settle after startup commands
                            sleep(Duration::from_secs(2)).await;
                            let set_value = format!("maxitemsininventory {}", max_items);
                            let data_json = serde_json::to_string(&set_value).unwrap_or_default();
                            let msg = serde_json::json!({
                                "type": "set",
                                "data": data_json
                            })
                            .to_string();
                            if let Err(e) = ws.send_message(&msg).await {
                                error!(
                                    "[Startup] Failed to send /cofl set maxitemsininventory {}: {}",
                                    max_items, e
                                );
                            } else {
                                info!("[Startup] Sent /cofl set maxitemsininventory {}", max_items);
                            }
                            // Push the configured listing duration to COFL so its
                            // own listings (createAuction) use it. No-op on a
                            // finder socket (set_list_hours checks is_finder).
                            sleep(Duration::from_secs(1)).await;
                            if let Err(e) = ws.set_list_hours(list_hours).await {
                                error!(
                                    "[Startup] Failed to send /cofl set listhours {}: {}",
                                    list_hours, e
                                );
                            }
                        });
                    }
                    // Send startup complete webhook
                    if let Some(webhook_url) = config_for_events.active_webhook_url() {
                        let url = webhook_url.to_string();
                        let name = ingame_name_for_events.clone();
                        let ah = config_for_events.enable_ah_flips;
                        let bz = config_for_events.enable_bazaar_flips;
                        let conn_id = cofl_connection_id_events
                            .lock()
                            .ok()
                            .and_then(|g| g.clone());
                        let premium = cofl_premium_events.lock().ok().and_then(|g| g.clone());
                        tokio::spawn(async move {
                            frikadellen_baf::webhook::send_webhook_startup_complete(
                                &name,
                                orders_cancelled,
                                ah,
                                bz,
                                conn_id.as_deref(),
                                premium.as_ref().map(|(t, e)| (t.as_str(), e.as_str())),
                                &url,
                            )
                            .await;
                        });
                    }
                }
                frikadellen_baf::bot::BotEvent::ItemPurchased {
                    item_name,
                    price,
                    buy_speed_ms: event_buy_speed_ms,
                    via_bed: event_via_bed,
                    purchased_at_ms: event_purchased_at_ms,
                } => {
                    // Send uploadScoreboard (with real data) and uploadTab to COFL
                    let ws = ws_client_for_events.clone();
                    let scoreboard_lines = bot_client_clone.get_scoreboard_lines();
                    tokio::spawn(async move {
                        let data_json = serde_json::to_string(&scoreboard_lines)
                            .unwrap_or_else(|_| "[]".to_string());
                        let scoreboard_msg =
                            serde_json::json!({"type": "uploadScoreboard", "data": data_json})
                                .to_string();
                        let tab_msg =
                            serde_json::json!({"type": "uploadTab", "data": "[]"}).to_string();
                        debug!(
                            "[ItemPurchased] Sending uploadScoreboard to COFL: {:?}",
                            scoreboard_lines
                        );
                        let _ = ws.send_message(&scoreboard_msg).await;
                        debug!("[ItemPurchased] Sending uploadTab to COFL (empty)");
                        let _ = ws.send_message(&tab_msg).await;
                    });
                    // Queue claim at Normal priority so any pending High-priority flip
                    // purchases run before we open the AH windows to collect.
                    // Skip claiming when inventory is near full to keep space for selling.
                    if bot_client_clone.is_inventory_near_full() {
                        warn!("[ItemPurchased] Skipping claim — inventory near full, prioritizing selling");
                        let baf_msg = "§f[§4BAF§f]: §e⚠ Inventory near full — skipping claim to keep space for selling".to_string();
                        print_mc_chat(&baf_msg);
                        let _ = chat_tx_events.send(baf_msg);
                    } else {
                        command_queue_clone.enqueue(
                            frikadellen_baf::types::CommandType::ClaimPurchasedItem,
                            frikadellen_baf::types::CommandPriority::Normal,
                            false,
                        );
                    }
                    // Look up stored flip data and update with real buy price + purchase time.
                    // Also grab the color-coded item name from the flip for colorful output.
                    // Buy speed comes from the event (view-open → escrow message).
                    // Exact pipeline timestamps (epoch ms): when the flip arrived over
                    // the COFL socket and when the purchase was accepted (escrow).
                    let event_now_ms = chrono::Utc::now().timestamp_millis();
                    let purchased_at_ms = event_purchased_at_ms.unwrap_or(event_now_ms);
                    let (
                        opt_target,
                        opt_profit,
                        colored_name,
                        opt_auction_uuid,
                        opt_finder,
                        opt_received_at_ms,
                        opt_list_at,
                    ) = {
                        let key = frikadellen_baf::utils::remove_minecraft_colors(&item_name)
                            .to_lowercase();
                        let offer = match flip_offers_events.lock() {
                            Ok(mut offers) => take_offer(&mut offers, &item_name, price),
                            Err(_) => None,
                        };
                        match flip_tracker_events.lock() {
                            Ok(mut tracker) => {
                                if let Some((flip, received_at)) = offer {
                                    tracker
                                        .insert(key.clone(), (flip, 0, received_at, received_at));
                                }
                                if let Some(entry) = tracker.get_mut(&key) {
                                    entry.1 = price; // actual buy price
                                                     // Receive time: entry.3 is the never-updated receive
                                                     // Instant; convert to epoch by subtracting its age
                                                     // from the event-handling time, not from purchasedAt.
                                    let (received_at_ms, _) = resolve_purchase_times(
                                        event_now_ms,
                                        entry.3.elapsed().as_millis() as u64,
                                        Some(purchased_at_ms),
                                    );
                                    entry.2 = Instant::now(); // purchase time
                                    let target = entry.0.target;
                                    let ah_fee = calculate_ah_fee(target);
                                    let expected_profit =
                                        target as i64 - price as i64 - ah_fee as i64;
                                    let uuid = entry.0.uuid.clone();
                                    let finder = entry.0.finder.clone();
                                    (
                                        Some(target),
                                        Some(expected_profit),
                                        entry.0.item_name.clone(),
                                        uuid,
                                        finder,
                                        Some(received_at_ms),
                                        entry.0.list_at,
                                    )
                                } else {
                                    (None, None, item_name.clone(), None, None, None, None)
                                }
                            }
                            Err(e) => {
                                warn!("Flip tracker lock failed at ItemPurchased: {}", e);
                                (None, None, item_name.clone(), None, None, None, None)
                            }
                        }
                    };
                    // Finder-bought items: if COFL doesn't list the item itself (e.g.
                    // running finder-only, or COFL has no data for it), request FRESH
                    // pricing from the finder's inventory RPC and list from those
                    // instructions — the flip's target-scaled listAt is deliberately
                    // NOT used (the buy target is a conservative estimate; the sell
                    // price is decided at listing time with live references, real
                    // competition and the cost-basis floor — the single listing
                    // logic). Only acts if the item is STILL in inventory after the
                    // grace window; `opt_list_at` presence is just the "finder
                    // listing enabled" signal (ws-config listingRecommendations).
                    if opt_finder.as_deref() == Some("BAF_FINDER")
                        && opt_list_at.filter(|&v| v > 0).is_some()
                    {
                        const COFL_LISTING_GRACE_SECS: u64 = 150;
                        let bc = bot_client_clone.clone();
                        let item = item_name.clone();
                        let ws = ws_client_for_events.clone();
                        let chat = chat_tx_events.clone();
                        tokio::spawn(async move {
                            sleep(Duration::from_secs(COFL_LISTING_GRACE_SECS)).await;
                            // Listed already (by COFL or manually) → gone from inventory.
                            let needle = frikadellen_baf::utils::remove_minecraft_colors(&item)
                                .to_lowercase();
                            let still_held = bc
                                .get_cached_inventory_json()
                                .and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok())
                                .and_then(|inv| {
                                    inv.get("slots").and_then(|s| s.as_array()).map(|slots| {
                                        slots.iter().any(|it| {
                                            it.get("displayName")
                                                .and_then(|v| v.as_str())
                                                .map(|n| {
                                                    frikadellen_baf::utils::remove_minecraft_colors(
                                                        n,
                                                    )
                                                    .to_lowercase()
                                                    .contains(&needle)
                                                })
                                                .unwrap_or(false)
                                        })
                                    })
                                })
                                .unwrap_or(false);
                            if !still_held {
                                return;
                            }
                            info!("[FinderListing] \"{}\" still in inventory after {}s — requesting fresh finder pricing (inventory RPC)", item, COFL_LISTING_GRACE_SECS);
                            let msg = format!(
                                    "§f[§4BAF§f]: §b📋 §r{}§r §7still held — asking finder for a fresh listing price",
                                    item
                                );
                            print_mc_chat(&msg);
                            let _ = chat.send(msg);
                            if let Some(inv) = bc.get_cached_inventory_json() {
                                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&inv) {
                                    let items =
                                        v.get("slots").cloned().unwrap_or(serde_json::json!([]));
                                    if let Err(e) = ws.send_inventory(&items, true).await {
                                        warn!("[FinderListing] inventory upload for pricing failed: {}", e);
                                    }
                                }
                            }
                        });
                    }
                    // Report the buy to the backend with full purchase detail (the
                    // all-flips channel renders it as a normal purchase webhook).
                    backend_handle_events.report_purchase(
                        &ingame_name_for_events,
                        &item_name,
                        price as i64,
                        opt_target.map(|t| t as i64),
                        opt_profit,
                        event_buy_speed_ms,
                        opt_finder.as_deref(),
                        bot_client_clone.get_purse(),
                        opt_auction_uuid.as_deref(),
                        event_via_bed,
                        opt_received_at_ms,
                        Some(purchased_at_ms),
                        // Opting out of sharing legendary flips also opts out of
                        // the public cool-flips channel — both are public feeds.
                        config_for_events.share_legendary_flips,
                    );
                    // Keep the buy price for the realised profit, booked when the
                    // sale is collected. Nothing is added to the total here.
                    frikadellen_baf::ah_ledger::record_buy(&item_name, price, opt_target);
                    // Print colorful purchase announcement (item rarity shown via color code)
                    let profit_str = opt_profit
                        .map(|p| {
                            let color = if p >= 0 { "§a" } else { "§c" };
                            format!(" §7| Expected profit: {}{}§r", color, format_coins(p))
                        })
                        .unwrap_or_default();
                    let kind_label = match event_via_bed {
                        Some(true) => " §7(§dBed§7)§r",
                        Some(false) => " §7(§6Nugget§7)§r",
                        None => "",
                    };
                    let speed_str = event_buy_speed_ms
                        .map(|ms| format!(" §7| Buy speed: §e{}ms{}§r", ms, kind_label))
                        .unwrap_or_default();
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §a✦ PURCHASED §r{}§r §7for §6{}§7 coins!{}{}",
                        colored_name,
                        format_coins(price as i64),
                        profit_str,
                        speed_str
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_events.send(baf_msg);
                    // Send webhook: for legendary/divine flips, send the styled
                    // webhook (with ping + color) instead of the regular purchase one.
                    let is_legendary_flip = opt_profit.is_some_and(|p| {
                        p >= frikadellen_baf::webhook::LEGENDARY_PROFIT_THRESHOLD as i64
                    });
                    // No flip was tracked for this buy: no finder, no target, so
                    // nothing to compute a profit from. That is what a hand-made
                    // `/viewauction` purchase looks like from here.
                    let is_unattributed_buy = opt_target.is_none() && opt_finder.is_none();
                    if is_unattributed_buy {
                        info!(
                            "[ItemPurchased] \"{}\" for {} coins has no flip data — treating as a manual purchase",
                            item_name, price
                        );
                    }
                    let opt_finder_for_flip = opt_finder.clone();
                    if is_legendary_flip {
                        if let Some(profit) = opt_profit {
                            // Send the legendary/divine styled webhook to the user's
                            // personal webhook (if configured).
                            if let Some(webhook_url) = config_for_events.active_webhook_url() {
                                let url = webhook_url.to_string();
                                let name = ingame_name_for_events.clone();
                                let item = item_name.clone();
                                let did =
                                    config_for_events.active_discord_id().map(|s| s.to_string());
                                let purse = bot_client_clone.get_purse();
                                let uuid_str = opt_auction_uuid.clone();
                                let finder = opt_finder_for_flip.clone();
                                if profit
                                    >= frikadellen_baf::webhook::DIVINE_PROFIT_THRESHOLD as i64
                                {
                                    tokio::spawn(async move {
                                        frikadellen_baf::webhook::send_webhook_divine_flip(
                                            &name,
                                            &item,
                                            price,
                                            opt_target,
                                            profit,
                                            purse,
                                            event_buy_speed_ms,
                                            event_via_bed,
                                            uuid_str.as_deref(),
                                            finder.as_deref(),
                                            did.as_deref(),
                                            opt_received_at_ms,
                                            Some(purchased_at_ms),
                                            &url,
                                        )
                                        .await;
                                    });
                                } else {
                                    tokio::spawn(async move {
                                        frikadellen_baf::webhook::send_webhook_legendary_flip(
                                            &name,
                                            &item,
                                            price,
                                            opt_target,
                                            profit,
                                            purse,
                                            event_buy_speed_ms,
                                            event_via_bed,
                                            uuid_str.as_deref(),
                                            finder.as_deref(),
                                            did.as_deref(),
                                            opt_received_at_ms,
                                            Some(purchased_at_ms),
                                            &url,
                                        )
                                        .await;
                                    });
                                }
                            }
                            // Notify the shared public channel only if the user opted
                            // in via `share_legendary_flips` (honoured here rather than
                            // always-on inside the webhook helper).
                            if config_for_events.share_legendary_flips {
                                let item_for_channel = item_name.clone();
                                let finder_for_channel = opt_finder_for_flip.clone();
                                tokio::spawn(async move {
                                    frikadellen_baf::webhook::send_webhook_flip_channel(
                                        &item_for_channel,
                                        price,
                                        opt_target,
                                        profit,
                                        event_buy_speed_ms,
                                        finder_for_channel.as_deref(),
                                    )
                                    .await;
                                });
                            }
                        }
                    } else if is_unattributed_buy {
                        // Bought outside the flip pipeline — a `/viewauction`
                        // purchase done by hand is the usual case. The ordinary
                        // purchase embed would render it as a flip with every
                        // field blank, so it gets its own one.
                        if let Some(webhook_url) = config_for_events.active_webhook_url() {
                            let url = webhook_url.to_string();
                            let name = ingame_name_for_events.clone();
                            let item = item_name.clone();
                            let purse = bot_client_clone.get_purse();
                            let uuid_str = opt_auction_uuid.clone();
                            tokio::spawn(async move {
                                frikadellen_baf::webhook::send_webhook_manual_purchase(
                                    &name,
                                    &item,
                                    price,
                                    purse,
                                    event_buy_speed_ms,
                                    uuid_str.as_deref(),
                                    &url,
                                )
                                .await;
                            });
                        }
                    } else {
                        // Regular purchase webhook for non-legendary flips
                        if let Some(webhook_url) = config_for_events.active_webhook_url() {
                            let url = webhook_url.to_string();
                            let name = ingame_name_for_events.clone();
                            let item = item_name.clone();
                            let purse = bot_client_clone.get_purse();
                            let uuid_str = opt_auction_uuid.clone();
                            tokio::spawn(async move {
                                frikadellen_baf::webhook::send_webhook_item_purchased(
                                    &name,
                                    &item,
                                    price,
                                    opt_target,
                                    opt_profit,
                                    purse,
                                    event_buy_speed_ms,
                                    event_via_bed,
                                    uuid_str.as_deref(),
                                    opt_finder.as_deref(),
                                    opt_received_at_ms,
                                    Some(purchased_at_ms),
                                    &url,
                                )
                                .await;
                            });
                        }
                    }
                }
                frikadellen_baf::bot::BotEvent::ItemSold {
                    item_name,
                    price,
                    buyer,
                } => {
                    frikadellen_baf::ah_claims::note_sale();
                    // Not interruptible: a buy cutting a claim off could take
                    // the claim's own "BIN Auction View" for the flip and click
                    // into a confirm window that never opens. Claims wait out
                    // the AH flip window instead.
                    command_queue_clone.enqueue(
                        frikadellen_baf::types::CommandType::ClaimSoldItem,
                        frikadellen_baf::types::CommandPriority::High,
                        false,
                    );
                    // Look up flip data to calculate actual profit + time to sell
                    let (opt_profit, opt_buy_price, opt_time_secs, opt_auction_uuid) = {
                        let key = frikadellen_baf::utils::remove_minecraft_colors(&item_name)
                            .to_lowercase();
                        match flip_tracker_events.lock() {
                            Ok(mut tracker) => {
                                if let Some(entry) = tracker.remove(&key) {
                                    let (flip, buy_price, purchase_time, _receive_time) = entry;
                                    if buy_price > 0 {
                                        let ah_fee = calculate_ah_fee(price);
                                        let profit =
                                            price as i64 - buy_price as i64 - ah_fee as i64;
                                        let time_secs = purchase_time.elapsed().as_secs();
                                        (Some(profit), Some(buy_price), Some(time_secs), flip.uuid)
                                    } else {
                                        (None, None, None, flip.uuid)
                                    }
                                } else {
                                    (None, None, None, None)
                                }
                            }
                            Err(e) => {
                                warn!("Flip tracker lock failed at ItemSold: {}", e);
                                (None, None, None, None)
                            }
                        }
                    };
                    // The AH ledger knows the claim tax and relist fees too. This is
                    // the figure for the messages below; the session total gets it
                    // once the coins are collected (see report_ah_collect).
                    let (opt_profit, opt_buy_price) =
                        match frikadellen_baf::ah_ledger::preview_sale(&item_name, price) {
                            Some((profit, cost)) => (Some(profit), Some(cost)),
                            None => (opt_profit, opt_buy_price),
                        };
                    backend_handle_events.report_event(
                        "sell",
                        &ingame_name_for_events,
                        Some(&item_name),
                        None,
                        Some(price as i64),
                        opt_profit,
                        false,
                    );
                    // Print colorful sold announcement
                    let profit_str = opt_profit
                        .map(|p| {
                            let color = if p >= 0 { "§a" } else { "§c" };
                            format!(" §7| Profit: {}{}§r", color, format_coins(p))
                        })
                        .unwrap_or_default();
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §6⚡ SOLD §r{} §7to §e{}§7 for §6{}§7 coins!{}",
                        item_name,
                        buyer,
                        format_coins(price as i64),
                        profit_str
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_events.send(baf_msg);
                    if let Some(webhook_url) = config_for_events.active_webhook_url() {
                        let url = webhook_url.to_string();
                        let name = ingame_name_for_events.clone();
                        let item = item_name.clone();
                        let b = buyer.clone();
                        let purse = bot_client_clone.get_purse();
                        let uuid_str = opt_auction_uuid.clone();
                        tokio::spawn(async move {
                            frikadellen_baf::webhook::send_webhook_item_sold(
                                &name,
                                &item,
                                price,
                                &b,
                                opt_profit,
                                opt_buy_price,
                                opt_time_secs,
                                purse,
                                uuid_str.as_deref(),
                                &url,
                            )
                            .await;
                        });
                    }
                    // Query Coflnet for authoritative session profit after each sale.
                    // `/cofl profit <ign> <days>` returns the total AH profit over
                    // the session window so the tracker stays in sync with Coflnet.
                    // Skip if session is too short for meaningful data (< ~15 min).
                    {
                        let days = (prev_secs_events as f64
                            + session_start.elapsed().as_secs_f64())
                            / SECS_PER_DAY;
                        if days >= 0.01 {
                            let ign = ingame_name_for_events.clone();
                            let args = format!("{} {:.4}", ign, days);
                            let data_json = serde_json::json!(args).to_string();
                            let message = serde_json::json!({
                                "type": "profit",
                                "data": data_json
                            })
                            .to_string();
                            let ws = ws_client_for_events.clone();
                            tokio::spawn(async move {
                                if let Err(e) = ws.send_message(&message).await {
                                    tracing::warn!(
                                        "[CoflProfit] Failed to send /cofl profit: {}",
                                        e
                                    );
                                }
                            });
                        }
                    }
                    // An AH auction sold — a listing slot just freed up.
                    // Proactively request `/cofl sellinventory` so COFL can
                    // immediately recommend items to list, instead of waiting
                    // for the user or periodic check.
                    if enable_ah_flips_events.load(Ordering::Relaxed) {
                        let ws_si = ws_client_for_events.clone();
                        let bot_si = bot_client_clone.clone();
                        tokio::spawn(async move {
                            // Small delay to let the claim complete first.
                            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                            // Upload fresh inventory then request sellinventory.
                            if let Some(inv_json) = bot_si.get_cached_inventory_json() {
                                let upload_msg = serde_json::json!({
                                    "type": "uploadInventory",
                                    "data": inv_json
                                })
                                .to_string();
                                let _ = ws_si.send_message(&upload_msg).await;
                                // Let COFL ingest the uploaded inventory before selling.
                                tokio::time::sleep(tokio::time::Duration::from_millis(600)).await;
                            }
                            let msg = serde_json::json!({
                                "type": "sellinventory",
                                "data": serde_json::to_string("").unwrap_or_default()
                            })
                            .to_string();
                            if let Err(e) = ws_si.send_message(&msg).await {
                                tracing::warn!("[SellInventory] Failed to auto-request sellinventory after auction sale: {}", e);
                            } else {
                                tracing::info!("[SellInventory] Auto-requested sellinventory after auction sale");
                            }
                        });
                    }
                }
                frikadellen_baf::bot::BotEvent::BazaarOrderPlaced {
                    item_name,
                    amount,
                    price_per_unit,
                    is_buy_order,
                } => {
                    backend_handle_events.report_event(
                        "order_placed",
                        &ingame_name_for_events,
                        Some(&item_name),
                        Some(amount),
                        Some(price_per_unit as i64),
                        None,
                        true,
                    );
                    frikadellen_baf::bazaar_sell_hold::note_placed(&item_name, is_buy_order);
                    // Track the order for the web panel and profit calculation on collect.
                    bazaar_tracker_events.add_order(
                        item_name.clone(),
                        amount,
                        price_per_unit,
                        is_buy_order,
                    );
                    let (order_color, order_type) = if is_buy_order {
                        ("§a", "BUY")
                    } else {
                        ("§c", "SELL")
                    };
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §6[BZ] {}{}§7 order placed: {}x {} @ §6{}§7 coins/unit",
                        order_color,
                        order_type,
                        amount,
                        item_name,
                        format_coins_f64(price_per_unit)
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_events.send(baf_msg);
                    if config_for_events.active_bazaar_webhook_url().is_some() {
                        // Batched into the periodic bazaar digest (see
                        // spawn_bazaar_digest_flusher) instead of one embed per order.
                        frikadellen_baf::webhook::digest_order_placed(
                            is_buy_order,
                            bot_client_clone.get_purse(),
                        );
                    }
                }
                frikadellen_baf::bot::BotEvent::AuctionListed {
                    item_name,
                    starting_bid,
                    duration_hours,
                } => {
                    backend_handle_events.report_event(
                        "list",
                        &ingame_name_for_events,
                        Some(&item_name),
                        None,
                        Some(starting_bid as i64),
                        None,
                        false,
                    );
                    // Listing fee, relists included.
                    frikadellen_baf::ah_ledger::record_listing(&item_name, starting_bid);
                    // Reset the idle-inventory timer so the 30-minute failsafe doesn't fire
                    // while items are being actively listed.
                    *last_auction_listed_at_events.lock().unwrap() = Instant::now();
                    // Claim it when it ends unsold (ah_claims).
                    frikadellen_baf::ah_claims::note_listing(
                        chrono::Utc::now().timestamp_millis() + duration_hours as i64 * 3_600_000,
                    );
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §a🏷️ BIN listed: §r{} §7@ §6{}§7 coins for §e{}h",
                        item_name,
                        format_coins(starting_bid as i64),
                        duration_hours
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_events.send(baf_msg);
                    if let Some(webhook_url) = config_for_events.active_webhook_url() {
                        let url = webhook_url.to_string();
                        let name = ingame_name_for_events.clone();
                        let item = item_name.clone();
                        let purse = bot_client_clone.get_purse();
                        let active_listings = bot_client_clone.active_auction_count();
                        tokio::spawn(async move {
                            frikadellen_baf::webhook::send_webhook_auction_listed(
                                &name,
                                &item,
                                starting_bid,
                                duration_hours,
                                purse,
                                active_listings,
                                &url,
                            )
                            .await;
                        });
                    }
                }
                frikadellen_baf::bot::BotEvent::AuctionCancelled {
                    item_name,
                    starting_bid,
                } => {
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §c❌ Auction cancelled: §r{} §7@ §6{}§7 coins",
                        item_name,
                        format_coins(starting_bid as i64)
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_events.send(baf_msg);
                    if let Some(webhook_url) = config_for_events.active_webhook_url() {
                        let url = webhook_url.to_string();
                        let name = ingame_name_for_events.clone();
                        let item = item_name.clone();
                        let purse = bot_client_clone.get_purse();
                        let remaining_listings = bot_client_clone.active_auction_count();
                        tokio::spawn(async move {
                            frikadellen_baf::webhook::send_webhook_auction_cancelled(
                                &name,
                                &item,
                                starting_bid,
                                purse,
                                remaining_listings,
                                &url,
                            )
                            .await;
                        });
                    }
                }
                frikadellen_baf::bot::BotEvent::AuctionRefusedStacked {
                    item_name,
                    count,
                    priced_count,
                } => {
                    let now = std::time::Instant::now();
                    let due = !last_stacked_warn
                        .get(&item_name)
                        .is_some_and(|t| now.duration_since(*t) < STACKED_WARN_COOLDOWN);
                    if due {
                        last_stacked_warn.insert(item_name.clone(), now);
                        let baf_msg = format!(
                            "§f[§4BAF§f]: §eWon't list §f{}§e — slot holds {}x but the price is for {}x.",
                            item_name, count, priced_count
                        );
                        print_mc_chat(&baf_msg);
                        let _ = chat_tx_events.send(baf_msg);
                    }
                }
                frikadellen_baf::bot::BotEvent::BazaarOrderCollected {
                    item_name,
                    is_buy_order,
                    claimed_amount,
                } => {
                    bazaar_tracker_events.note_claimed();
                    backend_handle_events.report_event(
                        "order_collected",
                        &ingame_name_for_events,
                        Some(&item_name),
                        claimed_amount,
                        None,
                        None,
                        true,
                    );
                    // Remove from tracker (best match by amount, not the newest).
                    let tracked_before = bazaar_tracker_events.order_count();
                    let order_data = bazaar_tracker_events.remove_collected_order(
                        &item_name,
                        is_buy_order,
                        claimed_amount,
                    );
                    if bazaar_tracker_events.order_count() < tracked_before {
                        frikadellen_baf::bazaar_sell_hold::note_freed();
                    }
                    // Determine the actual quantity collected.  `claimed_amount` is
                    // parsed from the "Filled: X/Y" lore in the Manage Orders window.
                    // Fall back to the tracker's original order amount when unavailable.
                    let actual_amount = claimed_amount
                        .or_else(|| order_data.as_ref().map(|o| o.amount))
                        .unwrap_or(0);
                    if let Some(ref order) = order_data {
                        // Store buy cost so we can compute profit when the sell offer is collected.
                        // BUY collections do NOT record profit — profit is only realized on SELL.
                        // Only record cost for the actually claimed quantity — a partial fill
                        // should not inflate the buy cost with the unfilled remainder.
                        if is_buy_order {
                            bazaar_tracker_events.record_buy_cost(
                                &item_name,
                                order.price_per_unit,
                                actual_amount,
                            );
                            info!(
                                "[BazaarProfit] Recorded buy cost for {} — {} x {:.0} coins/unit",
                                item_name, actual_amount, order.price_per_unit
                            );
                        }
                    } else {
                        debug!("[BazaarProfit] No tracked order for collected {} {} (may be from a previous session)",
                            if is_buy_order { "BUY" } else { "SELL" }, item_name);
                    }
                    // SELL profit comes from the bazaar ledger: Hypixel's "Claimed C
                    // coins from selling Nx ITEM" line (C is after tax) against the
                    // FIFO cost of the claimed buys. That line arrived just before
                    // this event and the ledger already booked it into the session
                    // total and the digest. Only when the ledger has no cost for the
                    // units (bought before it existed) does the local pooled cost
                    // stand in. Coflnet's `/cofl bz l` per-item figure is cumulative
                    // over many flips and is never used as one sale's profit.
                    //
                    // `digest_profit` is the profit this handler still has to add to
                    // the session total and the digest (fallback profits only).
                    let mut digest_profit: Option<i64> = None;
                    let opt_profit: Option<i64> = if !is_buy_order {
                        let ledger_sale = frikadellen_baf::bazaar_ledger::take_recent_sell_claim(
                            &item_name,
                            claimed_amount,
                        );
                        // Keep the local pool in step either way: only the sold units leave it.
                        let sold_units = ledger_sale.as_ref().map_or(actual_amount, |s| s.count);
                        let local_cost =
                            bazaar_tracker_events.take_buy_cost(&item_name, sold_units);
                        match ledger_sale {
                            Some(sale) if sale.profit.is_some() => {
                                let profit = sale.profit.unwrap_or_default().round() as i64;
                                info!("[BazaarProfit] SELL {} — {} units, received: {:.0}, buy: {:.0} (ledger FIFO), profit: {}",
                                    item_name, sale.count, sale.coins, sale.cost, profit);
                                Some(profit)
                            }
                            ledger_sale => {
                                // Proceeds: the claim line's coins when seen, else the
                                // order price less tax.
                                let bazaar_tax_rate = config_for_events.bazaar_tax_rate;
                                let proceeds =
                                    ledger_sale.as_ref().map(|s| s.coins).or_else(|| {
                                        order_data.as_ref().map(|o| {
                                            o.price_per_unit
                                                * actual_amount as f64
                                                * (1.0 - bazaar_tax_rate / 100.0)
                                        })
                                    });
                                match (proceeds, local_cost) {
                                    (Some(proceeds), Some((buy_ppu, _))) => {
                                        let buy_total = buy_ppu * sold_units as f64;
                                        let profit = (proceeds - buy_total).round() as i64;
                                        info!("[BazaarProfit] SELL {} — {} units, received: {:.0}, buy: {:.0} ({:.0}/ea, local tracker), profit: {}",
                                            item_name, sold_units, proceeds, buy_total, buy_ppu, profit);
                                        // A claim line the ledger could not price is not
                                        // in the session total yet; one not seen at all
                                        // may still arrive and be booked by the ledger.
                                        if ledger_sale.is_some() {
                                            digest_profit = Some(profit);
                                        }
                                        Some(profit)
                                    }
                                    _ => {
                                        info!("[BazaarProfit] SELL {} — {} units, no buy cost, skipping profit",
                                            item_name, sold_units);
                                        None
                                    }
                                }
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(p) = digest_profit {
                        profit_tracker_events.record_bz_profit(p);
                    }
                    let order_type = if is_buy_order { "BUY" } else { "SELL" };
                    info!(
                        "[BazaarOrders] Order collected: {} ({}) x{}",
                        item_name, order_type, actual_amount
                    );
                    // Build the collection message with prices and optional profit.
                    // Use actual_amount (from lore) instead of the tracker's original
                    // order amount so partial fills display correctly (e.g. "1x" not "4x").
                    let price_info = if let Some(ref order) = order_data {
                        let total = order.price_per_unit * actual_amount as f64;
                        format!(
                            " §7({}x @ §6{}§7 = §6{}§7 coins)",
                            actual_amount,
                            format_coins_f64(order.price_per_unit),
                            format_coins_f64(total)
                        )
                    } else {
                        String::new()
                    };
                    let profit_info = if let Some(profit) = opt_profit {
                        let (color, sign) = if profit >= 0 {
                            ("§a", "+")
                        } else {
                            ("§c", "")
                        };
                        format!(" §7→ {}{}{}§7 profit", color, sign, format_coins(profit))
                    } else {
                        String::new()
                    };
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §a✅ [BZ] {}§7 order collected: §r{}{}{}",
                        if is_buy_order { "BUY" } else { "SELL" },
                        item_name,
                        price_info,
                        profit_info
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_events.send(baf_msg);
                    // Send bazaar legendary flip to public channel (100M+ profit on SELL),
                    // only if the user opted in via `share_legendary_flips`.
                    if !is_buy_order && config_for_events.share_legendary_flips {
                        if let Some(profit) = opt_profit {
                            if profit >= frikadellen_baf::webhook::LEGENDARY_PROFIT_THRESHOLD as i64
                            {
                                let item_for_channel = item_name.clone();
                                let channel_amount = actual_amount;
                                let opt_ppu = order_data.as_ref().map(|o| o.price_per_unit);
                                tokio::spawn(async move {
                                    frikadellen_baf::webhook::send_webhook_bazaar_flip_channel(
                                        &item_for_channel,
                                        channel_amount,
                                        opt_ppu.unwrap_or(0.0),
                                        profit,
                                    )
                                    .await;
                                });
                            }
                        }
                    }
                    if config_for_events.active_bazaar_webhook_url().is_some() {
                        // Batched into the periodic bazaar digest (net profit is
                        // summed there) instead of one embed per collected order.
                        frikadellen_baf::webhook::digest_order_collected(
                            digest_profit,
                            bot_client_clone.get_purse(),
                        );
                    }
                    // After collecting a SELL order, request `/cofl bz h` for
                    // authoritative BZ session profit.  A few seconds' delay gives
                    // Coflnet time to register the completed flip in its database.
                    if !is_buy_order {
                        let ws_bz_h = ws_client_for_events.clone();
                        let ign_bz_h = ingame_name_for_events.clone();
                        let ss_bz_h = session_start;
                        let prev_bz_h = prev_secs_events;
                        tokio::spawn(async move {
                            tokio::time::sleep(tokio::time::Duration::from_secs(
                                BZ_LIST_REQUEST_DELAY_SECS + BZ_PROFIT_QUERY_EXTRA_DELAY_SECS,
                            ))
                            .await;
                            let days =
                                (prev_bz_h as f64 + ss_bz_h.elapsed().as_secs_f64()) / SECS_PER_DAY;
                            if days >= 0.01 {
                                let args = format!("h {} {:.4}", ign_bz_h, days);
                                let data_json = serde_json::json!(args).to_string();
                                let message = serde_json::json!({
                                    "type": "bz",
                                    "data": data_json
                                })
                                .to_string();
                                if let Err(e) = ws_bz_h.send_message(&message).await {
                                    tracing::warn!("[CoflBzH] Failed to send /cofl bz h after SELL collect: {}", e);
                                } else {
                                    tracing::info!("[CoflBzH] Auto-requested /cofl bz h after SELL order collected");
                                }
                            }
                        });
                    }
                }
                frikadellen_baf::bot::BotEvent::BazaarOrderCancelled {
                    item_name,
                    is_buy_order,
                    already_collected,
                } => {
                    frikadellen_baf::bazaar_sell_hold::note_freed();
                    // Also after a partial collect of the same order
                    // (already_collected): the tracker keeps a partly claimed
                    // order until its rest is cancelled. Its full amount is not
                    // what was cancelled then, so it is left out of the message.
                    let order_data = bazaar_tracker_events
                        .remove_order(&item_name, is_buy_order)
                        .filter(|_| !already_collected);
                    let order_type = if is_buy_order { "BUY" } else { "SELL" };
                    info!(
                        "[BazaarOrders] Order cancelled: {} ({})",
                        item_name, order_type
                    );
                    // Include amount and price in the cancel message so the user knows
                    // exactly which order was cancelled, not just the item name.
                    let detail_str = if let Some(ref order) = order_data {
                        let total = order.price_per_unit * order.amount as f64;
                        format!(
                            " §7({}x @ §6{}§7 = §6{}§7 coins)",
                            order.amount,
                            format_coins_f64(order.price_per_unit),
                            format_coins_f64(total)
                        )
                    } else {
                        String::new()
                    };
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §c🚫 [BZ] {}§7 order cancelled: §r{}{}",
                        if is_buy_order { "BUY" } else { "SELL" },
                        item_name,
                        detail_str
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_events.send(baf_msg);
                    if config_for_events.active_bazaar_webhook_url().is_some() {
                        // Batched into the periodic bazaar digest instead of one
                        // embed per cancelled order.
                        frikadellen_baf::webhook::digest_order_cancelled(
                            bot_client_clone.get_purse(),
                        );
                    }
                }
                frikadellen_baf::bot::BotEvent::BazaarOrderFilled {
                    item_name,
                    is_buy_order,
                } => {
                    // Mark the order as filled in the tracker so the periodic timer
                    // can skip ManageOrders when nothing needs collection.
                    if !item_name.is_empty() {
                        bazaar_tracker_events.mark_filled(&item_name, is_buy_order);
                    }
                    // When a SELL order is filled the flip is complete in Coflnet's
                    // view.  Request `/cofl bz l` (with a short delay so Coflnet
                    // finishes recording the flip) — the response is shown in chat;
                    // the session BZ total comes from the bazaar ledger.
                    if !is_buy_order {
                        let ws = ws_client_for_events.clone();
                        let ws2 = ws_client_for_events.clone();
                        let ign = ingame_name_for_events.clone();
                        let ss = session_start;
                        let prev_secs = prev_secs_events;
                        tokio::spawn(async move {
                            // Small delay to let Coflnet register the completed flip.
                            tokio::time::sleep(tokio::time::Duration::from_secs(
                                BZ_LIST_REQUEST_DELAY_SECS,
                            ))
                            .await;
                            let data_json = serde_json::json!("l").to_string();
                            let message = serde_json::json!({
                                "type": "bz",
                                "data": data_json
                            })
                            .to_string();
                            if let Err(e) = ws.send_message(&message).await {
                                tracing::warn!("[BZList] Failed to send /cofl bz l: {}", e);
                            } else {
                                tracing::info!(
                                    "[BZList] Auto-requested /cofl bz l after SELL fill"
                                );
                            }
                            // Also request `/cofl bz h <ign> <days>` for authoritative
                            // BZ session profit (same as AH `/cofl profit`).
                            let days =
                                (prev_secs as f64 + ss.elapsed().as_secs_f64()) / SECS_PER_DAY;
                            if days >= 0.01 {
                                let args = format!("h {} {:.4}", ign, days);
                                let data_json = serde_json::json!(args).to_string();
                                let message = serde_json::json!({
                                    "type": "bz",
                                    "data": data_json
                                })
                                .to_string();
                                if let Err(e) = ws2.send_message(&message).await {
                                    tracing::warn!("[CoflBzH] Failed to send /cofl bz h: {}", e);
                                } else {
                                    tracing::info!(
                                        "[CoflBzH] Auto-requested /cofl bz h {} {:.4}",
                                        ign,
                                        days
                                    );
                                }
                            }
                        });
                    }
                    // A bazaar buy/sell order was filled — trigger a ManageOrders run
                    // immediately so the items are collected without waiting for the next
                    // periodic check.  Only enqueue if bazaar flips are enabled and no
                    // ManageOrders is already queued.
                    //
                    // When inventory is full and the fill is a BUY order, skip
                    // triggering ManageOrders — collecting BUY items requires free
                    // inventory space that we don't have.  The periodic order-check
                    // timer will retry after the 90 s cooldown clears the flag.
                    // SELL fills are always collected (they yield coins, not items).
                    if enable_bazaar_flips_events.load(Ordering::Relaxed) {
                        if is_buy_order && bot_client_clone.is_inventory_full() {
                            info!("[BazaarOrders] BUY order filled but inventory full — deferring ManageOrders for \"{}\"", item_name);
                        } else if command_queue_clone.has_queued_manage_orders() {
                            // Only a queued one: a running one has usually read
                            // the window before this fill.
                            info!("[BazaarOrders] Order filled — ManageOrders already queued, skipping duplicate");
                        } else {
                            info!("[BazaarOrders] Order filled — queuing ManageOrders");
                            command_queue_clone.enqueue(
                                frikadellen_baf::types::CommandType::ManageOrders {
                                    cancel_open: false,
                                    target_item: None,
                                },
                                frikadellen_baf::types::CommandPriority::High,
                                true,
                            );
                        }
                    }
                }
                frikadellen_baf::bot::BotEvent::BazaarOrdersSnapshot {
                    ingame_orders,
                    claimable,
                    shown,
                } => {
                    bazaar_tracker_events.note_scan(claimable);
                    frikadellen_baf::bazaar_sell_hold::note_window(shown);
                    frikadellen_baf::bazaar_cleanup::note_snapshot(&ingame_orders, claimable);
                    let open_buys = ingame_orders.iter().filter(|o| o.1).count();
                    frikadellen_baf::webhook::digest_order_status(
                        open_buys,
                        ingame_orders.len() - open_buys,
                        claimable,
                    );
                    // Reconcile the tracker with the orders actually visible
                    // in the Bazaar Orders window so the web GUI stays in sync.
                    let removed = bazaar_tracker_events.reconcile_with_ingame(&ingame_orders);
                    if removed > 0 {
                        info!("[BazaarOrders] Reconciled tracker: removed {} stale entries not found in-game", removed);
                    }
                }
            }
        }
    });

    // Spawn WebSocket message handler
    let command_queue_clone = command_queue.clone();
    let config_clone = config.clone();
    let ws_client_clone = ws_client.clone();
    let bot_client_for_ws = bot_client.clone();
    let bazaar_flips_paused_ws = bazaar_flips_paused.clone();
    let bazaar_pause_until_ws = bazaar_pause_until.clone();
    let flip_tracker_ws = flip_tracker.clone();
    let flip_offers_ws = flip_offers.clone();
    let cofl_connection_id_ws = cofl_connection_id.clone();
    let cofl_premium_ws = cofl_premium.clone();
    let enable_ah_flips_ws = enable_ah_flips.clone();
    let enable_bazaar_flips_ws = enable_bazaar_flips.clone();
    let flip_intake_paused_ws = flip_intake_paused.clone();
    let flip_diag_ws = flip_diag.clone();
    let chat_tx_ws = chat_tx.clone();
    let detected_cofl_license_ws = detected_cofl_license.clone();
    let cofl_authenticated_ws = cofl_authenticated.clone();
    let ingame_names_ws = ingame_names.clone();
    let ingame_name_listing = ingame_name.clone();
    let license_default_sent_ws = license_default_sent.clone();
    let ingame_name_ws = ingame_name.clone();
    let bazaar_tracker_ws = bazaar_tracker.clone();
    let bz_gate_cfg = std::sync::Arc::new(frikadellen_baf::bazaar_gates::BuyGateConfig {
        tax_percent: config.bazaar_tax_rate,
        min_margin_percent: config.bazaar_buy_min_margin_percent,
        max_margin_percent: config.bazaar_buy_max_margin_percent,
        min_turnover_per_hour: config.bazaar_buy_min_turnover_per_hour as f64,
        max_spike_percent: config.bazaar_buy_max_spike_percent,
        volume_share: config.bazaar_buy_volume_share_percent / 100.0,
        max_order_value: config.bazaar_buy_max_order_value as f64,
        min_order_value: frikadellen_baf::bazaar_tracker::BAZAAR_BUY_MIN_VALUE,
        min_order_profit: config.bazaar_min_order_profit as f64,
        skip_items: config.bazaar_buy_skip_items.clone(),
    });
    // Own bazaar picks, on paper only (src/bazaar_picker.rs).
    {
        let tracker = bazaar_tracker.clone();
        let bot = bot_client.clone();
        frikadellen_baf::bazaar_picker::start(
            &config.bazaar_own_picks,
            (*bz_gate_cfg).clone(),
            bazaar_tracker.clone(),
            move || tracker.buy_block_reason(bot.empty_slot_count()),
        );
    }
    // Accumulator for `/cofl bz l` output: (total_profit, flip_count, last_update).
    // Reset when "Last Completed Bazaar Flips" header is seen; each parsed flip
    // line adds to the total.  A debounce task displays the summary after 2s idle.
    let bz_list_accum: Arc<std::sync::Mutex<(i64, usize, std::time::Instant)>> =
        Arc::new(std::sync::Mutex::new((0, 0, std::time::Instant::now())));
    // Per-item profit accumulator for `/cofl bz l` output (Coflnet's cumulative
    // per-item figures; never used as one sale's profit).
    let bz_list_items: Arc<std::sync::Mutex<std::collections::HashMap<String, (i64, u32)>>> =
        Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    // Bazaar recommendations held during the AH flip window come back here
    // once it is over and no AH buy is queued (src/bazaar_defer.rs).
    let (bz_replay_tx, mut bz_replay_rx) = tokio::sync::mpsc::unbounded_channel::<(
        Instant,
        frikadellen_baf::types::BazaarFlipRecommendation,
    )>();
    {
        let paused = bazaar_flips_paused.clone();
        let queue = command_queue.clone();
        let bot = bot_client.clone();
        tokio::spawn(frikadellen_baf::bazaar_defer::replay_loop(
            bz_replay_tx,
            move || {
                paused.load(Ordering::Relaxed)
                    || queue.critical_queued()
                    || matches!(bot.state(), frikadellen_baf::types::BotState::Purchasing)
            },
        ));
    }

    tokio::spawn(async move {
        use frikadellen_baf::types::{CommandPriority, CommandType};
        use frikadellen_baf::websocket::CoflEvent;

        loop {
            // Coflnet events first; a held bazaar recommendation only when
            // nothing else is waiting. `bz_replayed_at`: when a replayed one
            // first arrived (it keeps that age if a new window holds it).
            let (event, bz_replayed_at) = tokio::select! {
                biased;
                ev = ws_rx.recv() => match ev {
                    Some(ev) => (ev, None),
                    None => break,
                },
                Some((at, rec)) = bz_replay_rx.recv() => (CoflEvent::BazaarFlip(rec), Some(at)),
            };
            // Self-heal the auth latch. COFL_LOGGED_IN is the global truth and is
            // stored BEFORE the Authenticated event is queued, so if it is set the
            // session IS authenticated even if the event never reached this loop
            // (e.g. emitted by a multisocket secondary whose forwarder dropped it).
            // Latch here so a lost event can never wedge the bot into dropping
            // every COFL flip while the drop's own diagnostic line reports
            // cofl_logged_in=true. Runs before dispatch, so every gate below (AH
            // flips, bazaar, orders) sees a healed latch within one event. Never
            // bypasses a region-switch reset: it only fires while the flag is set.
            if !cofl_authenticated_ws.load(Ordering::Relaxed)
                && frikadellen_baf::websocket::COFL_LOGGED_IN.load(Ordering::Relaxed)
            {
                cofl_authenticated_ws.store(true, Ordering::Relaxed);
                info!("[Coflnet] Authentication confirmed (global COFL state) — flips enabled");
                let baf_msg =
                    "§f[§4BAF§f]: §aCoflnet authenticated — flip buying enabled".to_string();
                print_mc_chat(&baf_msg);
                let _ = chat_tx_ws.send(baf_msg);
            }
            match event {
                CoflEvent::Authenticated => {
                    // COFL confirmed the session is authenticated (loggedIn).
                    // This is the reliable signal that enables flip/order buying.
                    if !cofl_authenticated_ws.swap(true, Ordering::Relaxed) {
                        info!("[Coflnet] Authentication confirmed (loggedIn) — flips enabled");
                        let baf_msg = "§f[§4BAF§f]: §aCoflnet authenticated — flip buying enabled"
                            .to_string();
                        print_mc_chat(&baf_msg);
                        let _ = chat_tx_ws.send(baf_msg);
                    }
                }
                CoflEvent::AuctionFlip(flip) => {
                    // Finder flip feed: EVERY flip the private finder finds is
                    // queued for the feed webhook (opt-in via config), bought
                    // or not, before any gating. COFL flips never go there.
                    if flip.finder.as_deref() == Some("BAF_FINDER") {
                        frikadellen_baf::webhook::note_found_flip(&flip);
                    }

                    // Skip if AH flips are disabled. This gate used to `continue`
                    // with no log at all, so a bot with AH flips toggled off
                    // silently dropped every flip and looked perfectly healthy.
                    if !enable_ah_flips_ws.load(Ordering::Relaxed) {
                        flip_diag_ws.record_drop(
                            frikadellen_baf::state::FlipDropReason::AhDisabled,
                            &flip.item_name,
                        );
                        continue;
                    }

                    // Skip if the web panel's Disconnect button paused intake.
                    if flip_intake_paused_ws.load(Ordering::Relaxed) {
                        flip_diag_ws.record_drop(
                            frikadellen_baf::state::FlipDropReason::IntakePaused,
                            &flip.item_name,
                        );
                        continue;
                    }

                    // Block COFL flips until Coflnet auth is confirmed. Flips from our
                    // OWN finder don't depend on COFL at all — they must buy fine in
                    // finder-only mode (no COFL license/auth), so they bypass this gate.
                    let from_own_finder = flip.finder.as_deref() == Some("BAF_FINDER");
                    if !from_own_finder && !cofl_authenticated_ws.load(Ordering::Relaxed) {
                        // Say WHY it counts as unauthenticated. `signin_link_shown`
                        // is the discriminator that matters: true means COFL
                        // really did reject the session and the user must open
                        // the link; false means COFL is pushing flips to a
                        // session it never challenged. The loop latches auth from
                        // the global COFL_LOGGED_IN before every event, so reaching
                        // this branch with cofl_logged_in=true means the flag was
                        // stored after this event was already queued (transient,
                        // next flip passes) — it can no longer persist for a run.
                        let detail = format!(
                            "signin_link_shown={} cofl_logged_in={} finder_tag={}",
                            frikadellen_baf::websocket::COFL_AUTH_LINK_SHOWN
                                .load(Ordering::Relaxed),
                            frikadellen_baf::websocket::COFL_LOGGED_IN.load(Ordering::Relaxed),
                            flip.finder.as_deref().unwrap_or("<none>"),
                        );
                        flip_diag_ws.record_drop_detailed(
                            frikadellen_baf::state::FlipDropReason::CoflUnauthenticated,
                            &flip.item_name,
                            Some(&detail),
                        );
                        continue;
                    }

                    // Block flips until startup workflow is complete — the bot
                    // state can briefly be Idle between queued startup commands,
                    // so checking is_startup_in_progress() covers that gap.
                    if bot_client_for_ws.is_startup_in_progress() {
                        flip_diag_ws.record_drop(
                            frikadellen_baf::state::FlipDropReason::StartupInProgress,
                            &flip.item_name,
                        );
                        continue;
                    }

                    // Login bazaar cleanup: only huge flips are bought meanwhile.
                    if !frikadellen_baf::bazaar_cleanup::allows_ah_flip_now(
                        flip.target,
                        flip.starting_bid,
                    ) {
                        info!(
                            "[BzCleanup] Skipping AH flip during login cleanup (not huge): {} (~{:.1}M profit)",
                            flip.item_name,
                            frikadellen_baf::bazaar_cleanup::expected_flip_profit(flip.target, flip.starting_bid) as f64 / 1e6
                        );
                        flip_diag_ws.record_drop(
                            frikadellen_baf::state::FlipDropReason::StartupInProgress,
                            &flip.item_name,
                        );
                        continue;
                    }

                    // Allow flips even when bot is busy — the command queue
                    // uses Critical priority for PurchaseAuction which will
                    // preempt lower-priority commands.  Previously this gate
                    // silently dropped cofl flips whenever the bot was in
                    // ANY non-idle state (Purchasing, ManagingOrders, Bazaar,
                    // etc.), causing flips to be missed entirely.
                    // Only hard-block during Startup which indicates the bot
                    // is not yet ready to interact with Hypixel at all.
                    if bot_client_for_ws.state() == frikadellen_baf::types::BotState::Startup {
                        flip_diag_ws.record_drop(
                            frikadellen_baf::state::FlipDropReason::StartupState,
                            &flip.item_name,
                        );
                        continue;
                    }

                    // Skip AH flips when inventory is full — selling mode
                    if bot_client_for_ws.is_inventory_full() {
                        flip_diag_ws.record_drop(
                            frikadellen_baf::state::FlipDropReason::InventoryFull,
                            &flip.item_name,
                        );
                        continue;
                    }

                    // Queue the buy FIRST. The console/panel announcement and the
                    // tracker insert below used to run before this, and console
                    // writes can take milliseconds (especially on Windows). The
                    // tracker is only read on "You purchased", which arrives long
                    // after this, so inserting it second is safe.
                    // Buy-speed start time is set in execute_command when
                    // /viewauction is sent (command-send → coins-in-escrow).
                    let received_at = Instant::now();
                    flip_diag_ws.record_accepted();
                    command_queue_clone.enqueue(
                        CommandType::PurchaseAuction { flip: flip.clone() },
                        CommandPriority::Critical,
                        false, // Not interruptible
                    );
                    // After the enqueue, so it costs the buy nothing: the
                    // bazaar resumes a few seconds after the burst's last flip.
                    frikadellen_baf::stealth::note_ah_flip();

                    // Print colorful flip announcement (item name keeps its rarity color code)
                    let profit = flip.target.saturating_sub(flip.starting_bid);
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §eTrying to purchase flip: §r{}§r §7for §6{}§7 coins §7(Target: §6{}§7, Profit: §a{}§7)",
                        flip.item_name,
                        format_coins(flip.starting_bid as i64),
                        format_coins(flip.target as i64),
                        format_coins(profit as i64)
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_ws.send(baf_msg);

                    // Keep the flip for ItemPurchased, which moves it into the
                    // tracker. An offer that isn't bought must not replace the
                    // buy price of a held item with the same name.
                    {
                        let key = frikadellen_baf::utils::remove_minecraft_colors(&flip.item_name)
                            .to_lowercase();
                        if let Ok(mut offers) = flip_offers_ws.lock() {
                            offers.retain(|_, (_, at)| at.elapsed() < FLIP_OFFER_KEEP);
                            offers.insert(key, (flip, received_at));
                        }
                    }
                }
                CoflEvent::BazaarFlip(bazaar_flip) => {
                    // Skip if bazaar flips are disabled
                    if !enable_bazaar_flips_ws.load(Ordering::Relaxed) {
                        continue;
                    }

                    // Skip if the web panel's Disconnect button paused intake.
                    if flip_intake_paused_ws.load(Ordering::Relaxed) {
                        debug!(
                            "Skipping bazaar flip — intake paused (Disconnect): {}",
                            bazaar_flip.item_name
                        );
                        continue;
                    }

                    // Block flips until Coflnet auth is confirmed
                    if !cofl_authenticated_ws.load(Ordering::Relaxed) {
                        debug!(
                            "Skipping bazaar flip — Coflnet not yet authenticated: {}",
                            bazaar_flip.item_name
                        );
                        continue;
                    }

                    // Only skip during active startup phases (Startup / ManagingOrders).
                    // During ClaimingSold / ClaimingPurchased the flip is queued and will
                    // execute once the claim command finishes — matching TypeScript behaviour.
                    let bot_state = bot_client_for_ws.state();
                    if matches!(bot_state, frikadellen_baf::types::BotState::Startup)
                        || bot_client_for_ws.is_startup_in_progress()
                    {
                        debug!(
                            "Skipping bazaar flip during startup ({:?}): {}",
                            bot_state, bazaar_flip.item_name
                        );
                        continue;
                    }

                    // Determine order side so gate checks can distinguish
                    // BUY from SELL.  SELL orders should almost never be dropped
                    // because they empty inventory and free bazaar slots.
                    let effective_is_buy = bazaar_flip.effective_is_buy_order();
                    if !effective_is_buy {
                        frikadellen_baf::bot::note_sell_recommendation(
                            &bazaar_flip.item_name,
                            bazaar_flip.price_per_unit,
                        );
                    }

                    // AH flip window (matching bazaarFlipPauser.ts): hold the
                    // recommendation instead of dropping it. It comes back
                    // through here when the window is over (src/bazaar_defer.rs),
                    // so every check below runs on the state of that moment.
                    if bazaar_flips_paused_ws.load(Ordering::Relaxed) {
                        frikadellen_baf::bazaar_defer::hold(
                            bazaar_flip,
                            bz_replayed_at.unwrap_or_else(Instant::now),
                        );
                        continue;
                    }

                    // Skip if at the Bazaar order limit (21 orders).
                    // SELL orders are still accepted: they are queued and a
                    // ManageOrders run is triggered to free a slot before the
                    // sell order reaches the command processor.
                    if bot_client_for_ws.is_bazaar_at_limit() && effective_is_buy {
                        debug!(
                            "Skipping BUY bazaar flip — at order limit: {}",
                            bazaar_flip.item_name
                        );
                        continue;
                    }

                    // Skip if daily sell value limit reached
                    if bot_client_for_ws.is_bazaar_daily_limit() {
                        debug!(
                            "Skipping bazaar flip — daily sell value limit reached: {}",
                            bazaar_flip.item_name
                        );
                        continue;
                    }

                    // Skip BUY flips if there are filled orders waiting to be
                    // collected — they still occupy a slot until ManageOrders
                    // collects them.  SELL flips are always accepted because
                    // placing a sell order does not require a free slot.
                    if effective_is_buy && bazaar_tracker_ws.has_filled_orders() {
                        debug!(
                            "Skipping BUY bazaar flip — filled orders pending collection: {}",
                            bazaar_flip.item_name
                        );
                        continue;
                    }

                    // Never keep buying while filled orders sit unclaimed or the
                    // inventory is running out of room for AH flips.
                    if effective_is_buy {
                        if let Some(reason) =
                            bazaar_tracker_ws.buy_block_reason(bot_client_for_ws.empty_slot_count())
                        {
                            info!(
                                "[BazaarFlips] Not buying {} — {}",
                                bazaar_flip.item_name, reason
                            );
                            continue;
                        }
                    }

                    // The login bazaar cleanup places its own orders; Coflnet
                    // recommends again afterwards.
                    if frikadellen_baf::bazaar_cleanup::is_active() {
                        debug!(
                            "Bazaar flip skipped during login cleanup: {}",
                            bazaar_flip.item_name
                        );
                        continue;
                    }
                    // Skip during a short in-session pause (Coflnet recommends
                    // it again later; holding it would only make it stale).
                    if frikadellen_baf::stealth::micro_pause_active() {
                        debug!(
                            "Bazaar flips paused (short pause), skipping: {}",
                            bazaar_flip.item_name
                        );
                        continue;
                    }

                    // Skip BUY orders when inventory is full — items can't be
                    // collected from the bazaar without free inventory space.
                    // SELL orders are still accepted because they remove items
                    // from inventory, freeing space.
                    //
                    // Prevention: stop placing new BUY orders once the inventory is
                    // NEAR full (not just at 0), so the bot keeps headroom to claim
                    // already-filled buy orders and place sell orders instead of
                    // filling completely and deadlocking. SELL orders still flow.
                    if effective_is_buy && bot_client_for_ws.is_inventory_near_full() {
                        debug!(
                            "Skipping BUY bazaar flip — inventory near full: {}",
                            bazaar_flip.item_name
                        );
                        continue;
                    }

                    // BUY gates: live margin/volume/spike checks, exposure,
                    // skip list, and order sizing (src/bazaar_gates.rs).
                    // Unstackable units (books) are capped to free slots.
                    let mut bazaar_flip = bazaar_flip;
                    let order_amount = if effective_is_buy {
                        match gate_bazaar_buy(
                            &bazaar_flip.item_name,
                            bazaar_flip.item_tag.as_deref(),
                            bazaar_flip.price_per_unit,
                            bazaar_flip.amount,
                            &bazaar_tracker_ws,
                            bot_client_for_ws.empty_slot_count(),
                            frikadellen_baf::utils::is_unstackable_item(
                                &bazaar_flip.item_name,
                                bazaar_flip.item_tag.as_deref(),
                            ),
                            bot_client_for_ws.get_cached_inventory_json(),
                            &bz_gate_cfg,
                        ) {
                            Some((price, amount)) => {
                                bazaar_flip.price_per_unit = price;
                                amount
                            }
                            None => continue,
                        }
                    } else {
                        bazaar_flip.amount
                    };

                    let (order_color, order_label) = if effective_is_buy {
                        ("§a", "BUY")
                    } else {
                        ("§c", "SELL")
                    };
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §6[BZ] {}{}§7 order: §r{}§r §7x{} @ §6{}§7 coins/unit",
                        order_color,
                        order_label,
                        bazaar_flip.item_name,
                        order_amount,
                        format_coins_f64(bazaar_flip.price_per_unit)
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_ws.send(baf_msg);

                    // Queue the bazaar command.
                    // SELL orders go before BUY orders: unsold items block BUY
                    // collection and inventory space. High, not Critical: an AH
                    // buy can only interrupt a command of lower priority, and a
                    // dropped sell is recommended again by COFL.
                    let priority = if effective_is_buy {
                        CommandPriority::Normal
                    } else {
                        CommandPriority::High
                    };
                    let command_type = if effective_is_buy {
                        CommandType::BazaarBuyOrder {
                            item_name: bazaar_flip.item_name.clone(),
                            item_tag: bazaar_flip.item_tag.clone(),
                            amount: order_amount,
                            price_per_unit: bazaar_flip.price_per_unit,
                        }
                    } else {
                        CommandType::BazaarSellOrder {
                            item_name: bazaar_flip.item_name.clone(),
                            item_tag: bazaar_flip.item_tag.clone(),
                            amount: order_amount,
                            price_per_unit: bazaar_flip.price_per_unit,
                        }
                    };

                    command_queue_clone.enqueue(
                        command_type,
                        priority,
                        true, // Interruptible by AH flips
                    );

                    // When at the bazaar order limit and we just queued a SELL
                    // order, pre-queue a ManageOrders run so a filled/stale
                    // order gets collected or cancelled, freeing a slot before
                    // the sell order reaches the command processor.
                    if bot_client_for_ws.is_bazaar_at_limit()
                        && !effective_is_buy
                        && !command_queue_clone.has_manage_orders()
                    {
                        info!("[BazaarFlips] At order limit with SELL queued — pre-queuing ManageOrders to free a slot");
                        command_queue_clone.enqueue(
                            CommandType::ManageOrders {
                                cancel_open: false,
                                target_item: None,
                            },
                            CommandPriority::High,
                            false,
                        );
                    }
                }
                CoflEvent::CancelBazaarOrder(order) => {
                    // COFL asked us to cancel a specific open bazaar order,
                    // identified by item name + side (+ price to disambiguate
                    // multiple same-side orders for the same item).
                    let is_buy = order.effective_is_buy_order();
                    let side = if is_buy { "BUY" } else { "SELL" };

                    // Bazaar flips off → COFL does not get to drive the orders
                    // window either.  This is automatic management, same class
                    // as the periodic check; only the web panel's own cancel
                    // button (user-initiated) still goes through.
                    if !enable_bazaar_flips_ws.load(Ordering::Relaxed) {
                        debug!(
                            "Skipping cancelOrder — bazaar flips disabled: {}",
                            order.item_name
                        );
                        continue;
                    }

                    // Only act once Coflnet auth is confirmed — the order-cancel
                    // GUI flow is gated the same way flip buying is.
                    if !cofl_authenticated_ws.load(Ordering::Relaxed) {
                        debug!(
                            "Skipping cancelOrder — Coflnet not yet authenticated: {}",
                            order.item_name
                        );
                        continue;
                    }

                    let price = if order.price_per_unit > 0.0 {
                        Some(order.price_per_unit)
                    } else {
                        None
                    };

                    let msg = match price {
                        Some(p) => format!(
                            "§f[§4BAF§f]: §c🚫 [BZ] COFL cancel {} order: §r{} §7@ §6{:.1}",
                            side, order.item_name, p
                        ),
                        None => format!(
                            "§f[§4BAF§f]: §c🚫 [BZ] COFL cancel {} order: §r{}",
                            side, order.item_name
                        ),
                    };
                    info!(
                        "[COFL] cancelOrder requested: '{}' ({}){}",
                        order.item_name,
                        side,
                        price.map(|p| format!(" @ {:.1}", p)).unwrap_or_default()
                    );
                    print_mc_chat(&msg);
                    let _ = chat_tx_ws.send(msg);

                    // Reflect the intent in the tracker immediately: mark the
                    // order pending-cancel (so the ManageOrders reconcile pass
                    // doesn't re-add it from the pre-cancel window snapshot) and
                    // remove it from the panel. The in-game cancel happens
                    // asynchronously via the targeted ManageOrders run below.
                    bazaar_tracker_ws.mark_cancelling(&order.item_name, is_buy);
                    bazaar_tracker_ws.remove_order(&order.item_name, is_buy);

                    command_queue_clone.enqueue(
                        CommandType::ManageOrders {
                            cancel_open: true,
                            target_item: Some(frikadellen_baf::types::BazaarOrderTarget {
                                item_name: order.item_name.clone(),
                                is_buy,
                                price_per_unit: price,
                            }),
                        },
                        CommandPriority::Critical,
                        false,
                    );
                }
                CoflEvent::ChatMessage(msg) => {
                    // Parse "Your connection id is XXXX" (from chatMessage, matches TypeScript BAF.ts)
                    if let Some(cap) = msg.find("Your connection id is ") {
                        let rest = &msg[cap + "Your connection id is ".len()..];
                        let conn_id: String =
                            rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
                        if conn_id.len() == 32 {
                            info!("[Coflnet] Connection ID: {}", conn_id);
                            if let Ok(mut g) = cofl_connection_id_ws.lock() {
                                *g = Some(conn_id);
                            }
                        }
                    }
                    // Detect Coflnet authentication success.
                    // COFL sends "Hello <IGN> (<email>)" after successful auth, e.g.:
                    //   "[Coflnet]: Hello iLoveTreXitoCfg (tre********@****l.com)"
                    // The message may contain §-color codes. We look for "Hello "
                    // followed by a parenthesized email (with '@' inside) to avoid
                    // matching unrelated messages.
                    if !cofl_authenticated_ws.load(Ordering::Relaxed) {
                        if let Some(hello_pos) = msg.find("Hello ") {
                            let after_hello = &msg[hello_pos..];
                            // Expect "(…@…)" somewhere after "Hello "
                            if let (Some(open), Some(close)) =
                                (after_hello.find('('), after_hello.find(')'))
                            {
                                if open < close && after_hello[open..close].contains('@') {
                                    info!("[Coflnet] Authentication confirmed — flips enabled");
                                    cofl_authenticated_ws.store(true, Ordering::Relaxed);
                                    let baf_msg = "§f[§4BAF§f]: §aCoflnet authenticated — flip buying enabled".to_string();
                                    print_mc_chat(&baf_msg);
                                    let _ = chat_tx_ws.send(baf_msg);
                                }
                            }
                        }
                    }
                    // Parse "You have X until Y" premium info (from writeToChat/chatMessage)
                    // Format: "You have Premium Plus until 2026-Feb-10 08:55 UTC"
                    if let Some(cap) = msg.find("You have ") {
                        let rest = &msg[cap + "You have ".len()..];
                        if let Some(until_pos) = rest.find(" until ") {
                            let tier = rest[..until_pos].trim().to_string();
                            let expires_raw = &rest[until_pos + " until ".len()..];
                            let expires: String = expires_raw
                                .chars()
                                .take_while(|&c| c != '\n' && c != '\\')
                                .collect();
                            let expires = expires.trim().to_string();
                            if !tier.is_empty() && !expires.is_empty() {
                                info!("[Coflnet] Premium: {} until {}", tier, expires);
                                if let Ok(mut g) = cofl_premium_ws.lock() {
                                    *g = Some((tier, expires));
                                }
                                // License is already active on the current account —
                                // no need to send `/cofl license default` later.
                                license_default_sent_ws.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                    // Detect "You don't have a license for <ign>" and auto-send
                    // `/cofl license default <current_ign>` so the user's default
                    // account tier is applied to the current account.
                    if !license_default_sent_ws.load(Ordering::Relaxed) {
                        let clean_msg = frikadellen_baf::utils::remove_minecraft_colors(&msg);
                        if clean_msg.contains("don't have a license for") {
                            license_default_sent_ws.store(true, Ordering::Relaxed);
                            let ws = ws_client_clone.clone();
                            let ign = ingame_name_ws.clone();
                            info!("[LicenseDefault] No license detected — sending /cofl license default {}", ign);
                            let baf_msg = format!(
                                "§f[§4BAF§f]: §eNo license for §b{}§e — setting as default account...",
                                ign
                            );
                            print_mc_chat(&baf_msg);
                            let _ = chat_tx_ws.send(baf_msg);
                            tokio::spawn(async move {
                                if let Err(e) = ws.set_default_license(&ign).await {
                                    warn!("[LicenseDefault] Failed to set default license: {}", e);
                                }
                            });
                        }
                    }
                    // ---- `/cofl bz l` output parsing ----
                    // Coflnet sends "Last Completed Bazaar Flips" followed by lines like:
                    //   "2xJungle Key: 1.05M -> 287K => -768K(1)"
                    // Parse each flip line's profit and accumulate a running total.
                    // Per-item data is stored in the bazaar tracker so it can be used
                    // as a fallback profit source when local buy-cost tracking has
                    // no data for a sell.
                    {
                        let clean = frikadellen_baf::utils::remove_minecraft_colors(&msg);
                        if clean.contains("Last Completed Bazaar Flips") {
                            // Header line — reset the accumulators.
                            if let Ok(mut acc) = bz_list_accum.lock() {
                                *acc = (0, 0, std::time::Instant::now());
                            }
                            if let Ok(mut items) = bz_list_items.lock() {
                                items.clear();
                            }
                        } else if let Some(profit) = parse_bz_list_flip_profit(&clean) {
                            // Also parse per-item detail for fallback profit lookup.
                            if let Some((item_name, item_profit, flip_count)) =
                                parse_bz_list_flip_detail(&clean)
                            {
                                if let Ok(mut items) = bz_list_items.lock() {
                                    let entry = items.entry(item_name).or_insert((0, 0));
                                    entry.0 += item_profit;
                                    entry.1 += flip_count;
                                }
                            }
                            let should_spawn_summary = {
                                if let Ok(mut acc) = bz_list_accum.lock() {
                                    acc.0 += profit;
                                    acc.1 += 1;
                                    acc.2 = std::time::Instant::now();
                                    // Only spawn a summary task for the first flip
                                    // to avoid many duplicate summary outputs.
                                    acc.1 == 1
                                } else {
                                    false
                                }
                            };
                            if should_spawn_summary {
                                let accum = bz_list_accum.clone();
                                let items_clone = bz_list_items.clone();
                                let tracker = bazaar_tracker_ws.clone();
                                let tx = chat_tx_ws.clone();
                                tokio::spawn(async move {
                                    // Wait for the full list to arrive.
                                    tokio::time::sleep(tokio::time::Duration::from_secs(
                                        BZ_LIST_DEBOUNCE_SECS,
                                    ))
                                    .await;
                                    if let Ok(acc) = accum.lock() {
                                        let (total, count, _) = *acc;
                                        if count > 0 {
                                            // Display only: this is Coflnet's last few
                                            // flips, not the session. The session BZ total
                                            // is the bazaar ledger's realised profit.
                                            tracing::info!("[BZList] /cofl bz l: {} coins over its last {} flips", total, count);
                                            let (color, sign) = if total >= 0 {
                                                ("§a", "+")
                                            } else {
                                                ("§c", "")
                                            };
                                            let summary = format!(
                                                "§f[§4BAF§f]: §6[BZ List] §7{} flips, total profit: {}{}{}",
                                                count, color, sign, format_coins(total)
                                            );
                                            print_mc_chat(&summary);
                                            let _ = tx.send(summary);
                                        }
                                    }
                                    // Push per-item profit data to the tracker for
                                    // fallback use when computing sell order profit.
                                    if let Ok(items) = items_clone.lock() {
                                        if !items.is_empty() {
                                            tracker.set_bz_list_profits(items.clone());
                                            tracing::debug!(
                                                "[BZList] Stored per-item profits for {} items",
                                                items.len()
                                            );
                                        }
                                    }
                                });
                            }
                        }
                    }
                    // "Your sell-order for 64x X has been undercut by an order of
                    // 400x at 15,000.0 per unit".
                    if let Some((item, price)) = frikadellen_baf::bot::parse_sell_undercut(&msg) {
                        // Logged only: relists it triggered mostly went back up at
                        // the same price and lost their place in the queue.
                        info!(
                            "[BazaarFlips] Sell offer for {} undercut at {:.1}",
                            item, price
                        );
                    }
                    // Try to parse the Coflnet chat message as a bazaar flip recommendation.
                    // Coflnet may send flip recommendations as chat messages (e.g.
                    // "Recommending sell order: 2x Item at 30.1K per unit(1)") without a
                    // corresponding structured `bazaarFlip` WebSocket message.
                    if enable_bazaar_flips_ws.load(Ordering::Relaxed)
                        && cofl_authenticated_ws.load(Ordering::Relaxed)
                        && !frikadellen_baf::stealth::micro_pause_active()
                        && !flip_intake_paused_ws.load(Ordering::Relaxed)
                    {
                        if let Ok(Some(rec)) =
                            frikadellen_baf::handlers::BazaarFlipHandler::parse_bazaar_flip_message(
                                &msg,
                            )
                        {
                            let bot_state = bot_client_for_ws.state();
                            if bazaar_flips_paused_ws.load(Ordering::Relaxed) {
                                // AH flip window: held, and placed afterwards
                                // through the websocket path's checks.
                                frikadellen_baf::bazaar_defer::hold(rec, Instant::now());
                            } else if !matches!(
                                bot_state,
                                frikadellen_baf::types::BotState::Startup
                            ) {
                                let effective_is_buy = rec.effective_is_buy_order();
                                if !effective_is_buy {
                                    frikadellen_baf::bot::note_sell_recommendation(
                                        &rec.item_name,
                                        rec.price_per_unit,
                                    );
                                }

                                // Gate checks that only apply to BUY orders.
                                // SELL orders bypass these because they empty
                                // inventory and must not be silently dropped.
                                if effective_is_buy && bot_client_for_ws.is_bazaar_at_limit() {
                                    debug!(
                                        "Skipping BUY bazaar flip from chat — at order limit: {}",
                                        rec.item_name
                                    );
                                } else if bot_client_for_ws.is_bazaar_daily_limit() {
                                    debug!("Skipping bazaar flip from chat — daily sell value limit reached: {}", rec.item_name);
                                } else if effective_is_buy
                                    && bot_client_for_ws.is_inventory_near_full()
                                {
                                    debug!("Skipping BUY bazaar flip from chat — inventory near full: {}", rec.item_name);
                                } else if let Some(reason) = bazaar_tracker_ws
                                    .buy_block_reason(bot_client_for_ws.empty_slot_count())
                                    .filter(|_| effective_is_buy)
                                {
                                    info!(
                                        "[BazaarFlips] Not buying {} — {}",
                                        rec.item_name, reason
                                    );
                                } else if effective_is_buy && bazaar_tracker_ws.has_filled_orders()
                                {
                                    debug!("Skipping BUY bazaar flip from chat — filled orders pending: {}", rec.item_name);
                                } else {
                                    // Same BUY gates as the websocket path.
                                    let mut rec = rec;
                                    let order_amount = if effective_is_buy {
                                        match gate_bazaar_buy(
                                            &rec.item_name,
                                            rec.item_tag.as_deref(),
                                            rec.price_per_unit,
                                            rec.amount,
                                            &bazaar_tracker_ws,
                                            bot_client_for_ws.empty_slot_count(),
                                            frikadellen_baf::utils::is_unstackable_item(
                                                &rec.item_name,
                                                rec.item_tag.as_deref(),
                                            ),
                                            bot_client_for_ws.get_cached_inventory_json(),
                                            &bz_gate_cfg,
                                        ) {
                                            Some((price, amount)) => {
                                                rec.price_per_unit = price;
                                                amount
                                            }
                                            None => continue,
                                        }
                                    } else {
                                        rec.amount
                                    };

                                    let (order_color, order_label) = if effective_is_buy {
                                        ("§a", "BUY")
                                    } else {
                                        ("§c", "SELL")
                                    };
                                    let baf_msg = format!(
                                    "§f[§4BAF§f]: §6[BZ] {}{}§7 order: §r{}§r §7x{} @ §6{}§7 coins/unit",
                                    order_color, order_label,
                                    rec.item_name,
                                    order_amount,
                                    format_coins_f64(rec.price_per_unit)
                                );
                                    print_mc_chat(&baf_msg);
                                    let _ = chat_tx_ws.send(baf_msg);

                                    let priority = if effective_is_buy {
                                        CommandPriority::Normal
                                    } else {
                                        CommandPriority::High
                                    };
                                    let command_type = if effective_is_buy {
                                        CommandType::BazaarBuyOrder {
                                            item_name: rec.item_name.clone(),
                                            item_tag: rec.item_tag.clone(),
                                            amount: order_amount,
                                            price_per_unit: rec.price_per_unit,
                                        }
                                    } else {
                                        CommandType::BazaarSellOrder {
                                            item_name: rec.item_name.clone(),
                                            item_tag: rec.item_tag.clone(),
                                            amount: order_amount,
                                            price_per_unit: rec.price_per_unit,
                                        }
                                    };
                                    command_queue_clone.enqueue(command_type, priority, true);
                                    info!("[BazaarFlips] Queued {} order from chat message: {} x{} @ {:.0}",
                                    order_label, rec.item_name, rec.amount, rec.price_per_unit);

                                    // When at the bazaar order limit and we just queued a SELL
                                    // order, pre-queue a ManageOrders run to free a slot.
                                    if bot_client_for_ws.is_bazaar_at_limit()
                                        && !effective_is_buy
                                        && !command_queue_clone.has_manage_orders()
                                    {
                                        info!("[BazaarFlips] At order limit with SELL queued (chat) — pre-queuing ManageOrders to free a slot");
                                        command_queue_clone.enqueue(
                                            CommandType::ManageOrders {
                                                cancel_open: false,
                                                target_item: None,
                                            },
                                            CommandPriority::High,
                                            false,
                                        );
                                    }
                                } // end gate checks
                            }
                        }
                    }
                    // Display COFL chat messages with proper color formatting
                    // These are informational messages and should NOT be sent to Hypixel server
                    if config_clone.use_cofl_chat {
                        // Print with color codes if the message contains them
                        print_mc_chat(&msg);
                    } else {
                        // Still show in debug mode but without color formatting
                        debug!("[COFL Chat] {}", msg);
                    }
                    // Broadcast to web panel clients
                    let _ = chat_tx_ws.send(msg);
                }
                CoflEvent::Command(cmd) => {
                    info!("Received command from Coflnet: {}", cmd);

                    // Check if this is a /cofl or /baf command that should be sent back to websocket
                    // Match TypeScript consoleHandler.ts - parse and route commands properly
                    let lowercase_cmd = cmd.trim().to_lowercase();
                    if lowercase_cmd.starts_with("/cofl") || lowercase_cmd.starts_with("/baf") {
                        // Parse /cofl command like the console handler does
                        let parts: Vec<&str> = cmd.split_whitespace().collect();
                        if parts.len() > 1 {
                            let command = parts[1].to_string(); // Clone to own the data
                            let args = parts[2..].join(" ");

                            // Region switch: COFL's `/cofl switchregion` asks the bot to
                            // reconnect to a different modsocket via a `connect <url>`
                            // command. This must be executed locally — repoint the live
                            // socket — NOT echoed back over the socket (which silently
                            // failed and left the bot on an unreachable regional host,
                            // e.g. an unresolvable us.sky.coflnet.com).
                            //
                            // Deliberately NOT written to config.toml. COFL redirects
                            // every user to their nearest modsocket on its own, so the
                            // plain `sky.coflnet.com` default is right for all regions
                            // and nobody has to set a regional host by hand. Persisting
                            // the target pinned the config to one region forever, and
                            // re-running the redirect on the next start would only
                            // arrive at the same place anyway.
                            if command == "connect" && !args.is_empty() {
                                // COFL fully switched to TLS. It may hand us a
                                // scheme-less host ("us-sky.coflnet.com/modsocket")
                                // or, on older paths, a plaintext "ws://" URL. Force
                                // the secure scheme either way so a region switch
                                // never downgrades the bot to a plaintext socket the
                                // regional server now refuses.
                                let raw = args.trim();
                                let host = raw
                                    .strip_prefix("wss://")
                                    .or_else(|| raw.strip_prefix("ws://"))
                                    .unwrap_or(raw);
                                let new_url = format!("wss://{}", host);
                                // The entry host repeats its redirect on every
                                // connect; following it to a host that just
                                // failed would bounce between the two forever.
                                if !ws_client_clone.accepts_region(&new_url) {
                                    info!("[RegionSwitch] Ignoring /cofl connect to {} — already there, or it failed in the last 30 minutes", new_url);
                                    continue;
                                }
                                info!("[RegionSwitch] /cofl connect → reconnecting to {}", new_url);
                                let _ = chat_tx_ws.send(format!(
                                    "§f[§4BAF§f]: §bSwitching server → §e{}§7 (reconnecting)…",
                                    new_url
                                ));
                                // The regional host may not recognise the carried-over
                                // session, so don't let the ongoing buy/order gates keep
                                // trusting the connection being replaced — CoflWebSocket
                                // resets its own auth statics, this is the mirror on the
                                // main-loop side.
                                cofl_authenticated_ws.store(false, Ordering::Relaxed);
                                let ws = ws_client_clone.clone();
                                tokio::spawn(async move {
                                    ws.switch_region(&new_url).await;
                                });
                                // NOT `return`: this arm is inside the `while let Some(event) =
                                // ws_rx.recv().await` loop that drains every COFL event (flips,
                                // chat, auth) for the rest of the process — `return` here would
                                // exit that whole task, not just this command, so the FIRST
                                // region switch would silently kill flip intake forever (the bot
                                // prints "Switching server…" and then never processes another
                                // event). `continue` skips only the "echo command back to
                                // websocket" fallthrough below, which is the actual intent.
                                continue;
                            }

                            // Send to websocket with command as type (JSON-stringified data)
                            let ws = ws_client_clone.clone();
                            let inv_client = bot_client_for_ws.clone();
                            let is_sellinventory = command == "sellinventory";
                            tokio::spawn(async move {
                                // For sellinventory: upload the current inventory first so COFL
                                // has fresh data before processing the sell command.
                                if is_sellinventory {
                                    if let Some(inv_json) = inv_client.get_cached_inventory_json() {
                                        info!("[Inventory] sellinventory: uploading inventory first ({} bytes)", inv_json.len());
                                        let upload_msg = serde_json::json!({
                                            "type": "uploadInventory",
                                            "data": inv_json
                                        })
                                        .to_string();
                                        if let Err(e) = ws.send_message(&upload_msg).await {
                                            error!("[Inventory] sellinventory: failed to pre-upload inventory: {}", e);
                                        } else {
                                            // Give COFL a moment to ingest the uploaded inventory
                                            // before it processes the sellinventory request.
                                            // Without this the sell command frequently arrives
                                            // before the new inventory is stored, so COFL sells
                                            // against stale/empty data and "does nothing".
                                            sleep(Duration::from_millis(600)).await;
                                        }
                                    } else {
                                        warn!("[Inventory] sellinventory: no cached inventory to upload");
                                    }
                                }

                                let data_json = serde_json::to_string(&args)
                                    .unwrap_or_else(|_| "\"\"".to_string());
                                let message = serde_json::json!({
                                    "type": command,
                                    "data": data_json
                                })
                                .to_string();

                                if let Err(e) = ws.send_message(&message).await {
                                    error!("Failed to send /cofl command to websocket: {}", e);
                                } else {
                                    info!("Sent /cofl {} to websocket", command);
                                }
                            });
                        }
                    } else {
                        // Execute non-cofl commands sent by Coflnet to Minecraft
                        // This matches TypeScript behavior: bot.chat(data) for non-cofl commands
                        command_queue_clone.enqueue(
                            CommandType::SendChat { message: cmd },
                            CommandPriority::High,
                            false, // Not interruptible
                        );
                    }
                }
                // Handle advanced message types (matching TypeScript BAF.ts)
                CoflEvent::GetInventory => {
                    // TypeScript handles getInventory DIRECTLY in the WS message handler,
                    // calling JSON.stringify(bot.inventory) and sending immediately — no queue.
                    // Hypixel and COFL are separate entities; inventory upload never needs to
                    // wait for a Hypixel command slot, so we do the same here.
                    info!("COFL requested getInventory — sending cached inventory");
                    if let Some(inv_json) = bot_client_for_ws.get_cached_inventory_json() {
                        let payload_bytes = inv_json.len();
                        debug!(
                            "[Inventory] Uploading to COFL: payload {} bytes",
                            payload_bytes
                        );
                        info!("[Inventory] uploadInventory: {} bytes", payload_bytes);
                        debug!("[Inventory] uploadInventory payload: {}", inv_json);
                        let message = serde_json::json!({
                            "type": "uploadInventory",
                            "data": inv_json
                        })
                        .to_string();
                        let ws = ws_client_clone.clone();
                        tokio::spawn(async move {
                            if let Err(e) = ws.send_message(&message).await {
                                error!("Failed to upload inventory to websocket: {}", e);
                            } else {
                                info!("Uploaded inventory to COFL ({} bytes)", payload_bytes);
                            }
                        });
                    } else {
                        warn!("getInventory received but no cached inventory yet — ignoring");
                    }
                }
                CoflEvent::TradeResponse => {
                    debug!("Processing tradeResponse - clicking accept button");
                    // TypeScript: clicks slot 39 after checking for "Deal!" or "Warning!"
                    // Sleep is handled in TypeScript before clicking - we'll do the same
                    command_queue_clone.enqueue(
                        CommandType::ClickSlot { slot: 39 },
                        CommandPriority::High,
                        false,
                    );
                }
                CoflEvent::PrivacySettings(data) => {
                    // TypeScript stores this in bot.privacySettings
                    debug!("Received privacySettings: {}", data);
                }
                CoflEvent::SwapProfile(profile_name) => {
                    info!("Processing swapProfile request: {}", profile_name);
                    command_queue_clone.enqueue(
                        CommandType::SwapProfile { profile_name },
                        CommandPriority::High,
                        false,
                    );
                }
                CoflEvent::CreateAuction(data) => {
                    info!("Processing createAuction request");
                    // Parse the auction data
                    match serde_json::from_str::<serde_json::Value>(&data) {
                        Ok(auction_data) => {
                            // Field is "price" in COFL protocol (not "startingBid")
                            let item_raw = auction_data.get("itemName").and_then(|v| v.as_str());
                            let price = auction_data.get("price").and_then(|v| v.as_u64());
                            let duration = auction_data.get("duration").and_then(|v| v.as_u64());
                            // Also extract slot (mineflayer inventory slot 9-44) and id
                            let item_slot = auction_data.get("slot").and_then(|v| v.as_u64());
                            let item_id = auction_data
                                .get("id")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());

                            // If itemName is null/absent, fall back to looking up the display
                            // name from the bot's cached inventory at the given slot.
                            // COFL sends null itemName in some protocol versions.
                            let item_raw_resolved: Option<String> = item_raw
                                .map(|s| s.to_string())
                                .or_else(|| {
                                    let slot = item_slot?;
                                    // Mineflayer inventory slots are 9-44 (player inventory).
                                    // Reject values outside this range to avoid silent OOB access.
                                    if !(9..=44).contains(&slot) {
                                        warn!("[createAuction] slot {} is out of valid inventory range 9-44", slot);
                                        return None;
                                    }
                                    let inv_json = bot_client_for_ws.get_cached_inventory_json()?;
                                    let inv: serde_json::Value = serde_json::from_str(&inv_json).ok()?;
                                    let slots = inv.get("slots")?.as_array()?;
                                    let item = slots.get(slot as usize)?;
                                    if item.is_null() {
                                        return None;
                                    }
                                    // Prefer displayName (human-readable), then registry name
                                    item.get("displayName")
                                        .and_then(|v| v.as_str())
                                        .or_else(|| item.get("name").and_then(|v| v.as_str()))
                                        .map(|s| s.to_string())
                                });

                            if item_raw.is_none() {
                                if let Some(ref resolved) = item_raw_resolved {
                                    info!("[createAuction] Resolved null itemName from inventory slot {:?}: {}", item_slot, resolved);
                                } else {
                                    warn!("[createAuction] itemName is null and could not be resolved from inventory slot {:?}", item_slot);
                                }
                            }

                            match (item_raw_resolved.as_deref(), price, duration) {
                                (Some(item_raw), Some(price), Some(duration)) => {
                                    // Strip Minecraft color codes (§X) from item name
                                    let item_name =
                                        frikadellen_baf::utils::remove_minecraft_colors(item_raw);

                                    frikadellen_baf::listing_guard::note_create_auction(&item_name);

                                    // The item itself, wherever it lies now: tag and
                                    // rarity are read from there, never from another
                                    // item in the slot Coflnet named.
                                    let inventory_json =
                                        bot_client_for_ws.get_cached_inventory_json();
                                    let held = inventory_json
                                        .as_deref()
                                        .map(frikadellen_baf::listing_guard::held_items)
                                        .unwrap_or_default();
                                    let (own_slot, single) =
                                        match frikadellen_baf::listing_guard::resolve_listing(
                                            &held,
                                            &item_name,
                                            item_slot,
                                            item_id.as_deref(),
                                        ) {
                                            Some(h) => (Some(h.slot as u64), h.count == 1),
                                            None => (None, false),
                                        };
                                    // (buy price, target) for the price floors: only for
                                    // a single item, Coflnet's price is per item.
                                    let unit_buy = single
                                        .then(|| tracked_unit_buy(&flip_tracker_ws, &item_name))
                                        .flatten();

                                    // Was the ORIGINAL flip unprofitable at the time of
                                    // purchase? We compare the COFL target price
                                    // (entry.0.target) against the actual buy price (entry.1).
                                    // Such an item used to stay in the inventory unlisted;
                                    // now it is listed at Coflnet's price, but never more than 5%
                                    // under cost after fees unless it crashed: its lowest
                                    // comparable BIN is over 20% under the buy price. `Some(buy)` here.
                                    let unprofitable_buy: Option<u64> =
                                        unit_buy.and_then(|(buy_price, target)| {
                                            if target == 0 {
                                                return None;
                                            }
                                            let ah_fee = calculate_ah_fee(target);
                                            let expected_profit =
                                                target as i64 - buy_price as i64 - ah_fee as i64;
                                            (expected_profit < 0).then(|| {
                                                warn!("[createAuction] Originally-unprofitable flip: {} — target {} - buy {} - fee {} = {} coins; listing anyway, floor 5% under cost",
                                                    item_name, target, buy_price, ah_fee, expected_profit);
                                                buy_price
                                            })
                                        });

                                    // do_not_relist blocklist (COFL + finder): hold the item
                                    // instead of auto-relisting when its item id, originating
                                    // finder, or expected profit matches the configured rules.
                                    let (blk_finder, blk_profit) =
                                        tracked_finder_profit(&flip_tracker_ws, &item_name);
                                    if let Some(reason) = config_clone.relist_block_reason(
                                        item_id.as_deref(),
                                        blk_finder.as_deref(),
                                        blk_profit,
                                    ) {
                                        info!(
                                            "[Relist] Won't relist \"{}\" — {}",
                                            item_name, reason
                                        );
                                        let baf_msg = format!(
                                            "§f[§4BAF§f]: §e🛑 Won't relist §r{}§r §7— {}",
                                            item_name, reason
                                        );
                                        print_mc_chat(&baf_msg);
                                        let _ = chat_tx_ws.send(baf_msg);
                                        continue;
                                    }

                                    // Hypixel already refused this exact item ("You cannot
                                    // auction this item!"): don't burn ~9 s of queue on it again.
                                    if item_id
                                        .as_deref()
                                        .is_some_and(frikadellen_baf::bot::is_unauctionable)
                                    {
                                        info!(
                                            "[createAuction] Skipping \"{}\" — Hypixel refused to auction it earlier this session",
                                            item_name
                                        );
                                        continue;
                                    }

                                    // An originally-unprofitable flip (see above): Coflnet's
                                    // price, floored at a 5% loss, unless the lowest BIN
                                    // shows the item crashed. Needs HTTP for the lowest
                                    // BIN, so it runs in its own task like new items.
                                    if let Some(buy_price) = unprofitable_buy {
                                        let comparable = own_slot.and_then(|slot| {
                                            frikadellen_baf::new_item_pricing::comparable_inputs(
                                                inventory_json.as_deref()?,
                                                slot,
                                            )
                                        });
                                        let ign = ingame_name_listing.clone();
                                        let flag = bazaar_flips_paused_ws.clone();
                                        let queue = command_queue_clone.clone();
                                        let tracker = flip_tracker_ws.clone();
                                        let chat_tx = chat_tx_ws.clone();
                                        tokio::spawn(async move {
                                            let lbin = match &comparable {
                                                Some((tag, rarity)) => {
                                                    frikadellen_baf::new_item_pricing::comparable_lbin(
                                                        tag, &item_name, rarity, &ign,
                                                    )
                                                    .await
                                                }
                                                None => None,
                                            };
                                            let list_price =
                                                frikadellen_baf::new_item_pricing::unprofitable_flip_price(
                                                    price, buy_price, lbin,
                                                );
                                            let crashed =
                                                frikadellen_baf::new_item_pricing::crash_confirmed(
                                                    buy_price, lbin,
                                                );
                                            info!(
                                                "[createAuction] Listing originally-unprofitable \"{}\" at {} (Coflnet {}, bought {}, lowest BIN {:?}{})",
                                                item_name,
                                                list_price,
                                                price,
                                                buy_price,
                                                lbin,
                                                if crashed { ", crashed: no floor" } else { "" }
                                            );
                                            let baf_msg = format!(
                                                "§f[§4BAF§f]: §e⚠ Listing §r{}§r §7at §6{}§7 (bought {}, original flip was unprofitable{})",
                                                item_name,
                                                format_coins(list_price as i64),
                                                format_coins(buy_price as i64),
                                                if crashed { ", item crashed" } else { "" }
                                            );
                                            print_mc_chat(&baf_msg);
                                            let _ = chat_tx.send(baf_msg);
                                            let deadline = tokio::time::Instant::now()
                                                + tokio::time::Duration::from_secs(30);
                                            while flag.load(Ordering::Relaxed)
                                                && tokio::time::Instant::now() < deadline
                                            {
                                                sleep(Duration::from_millis(250)).await;
                                            }
                                            sleep(challenge_settle_wait(&tracker, &item_name))
                                                .await;
                                            let list_price = challenge_capped_price(
                                                &tracker, &item_name, list_price,
                                            );
                                            queue.enqueue(
                                                CommandType::SellToAuction {
                                                    item_name,
                                                    starting_bid: list_price,
                                                    duration_hours: duration,
                                                    item_slot,
                                                    item_id,
                                                    // COFL createAuction prices ONE item
                                                    priced_count: 1,
                                                },
                                                CommandPriority::High,
                                                false,
                                            );
                                        });
                                        continue;
                                    }

                                    // Every other listing: never under the cheapest
                                    // comparable BIN or the median of recent sales
                                    // (new_item_pricing::raise_to_market).
                                    let lbin_rule = config_clone.comparable_lbin_pricing;
                                    let comparable =
                                        if lbin_rule || config_clone.sold_median_pricing {
                                            own_slot.and_then(|slot| {
                                            frikadellen_baf::new_item_pricing::comparable_inputs(
                                                inventory_json.as_deref()?,
                                                slot,
                                            )
                                        })
                                        } else {
                                            None
                                        };
                                    // The 5% loss cap also covers flips that looked good
                                    // when bought and whose price fell since. `Some(buy)`
                                    // only when Coflnet's price is under the floor and
                                    // the buy price is certainly this copy's.
                                    let loss_cap_buy = unit_buy
                                        .map(|(buy_price, _)| buy_price)
                                        .filter(|b| {
                                            price
                                                < frikadellen_baf::new_item_pricing::max_loss_floor(
                                                    *b,
                                                )
                                        })
                                        .filter(|_| {
                                            is_only_copy(
                                                &held,
                                                bot_client_for_ws
                                                    .get_cached_my_auctions_json()
                                                    .as_deref(),
                                                &item_name,
                                            )
                                        });
                                    // New items: list under the lowest BIN, not at
                                    // Coflnet's median. Needs HTTP, so it runs in its
                                    // own task and enqueues from there.
                                    let lbin_tag = if config_clone.new_item_lbin_relist
                                        && frikadellen_baf::new_item_pricing::lbin_applies(
                                            &item_name,
                                        ) {
                                        own_slot.and_then(|slot| {
                                            let inv: serde_json::Value =
                                                serde_json::from_str(inventory_json.as_deref()?)
                                                    .ok()?;
                                            inv.get("slots")?
                                                .as_array()?
                                                .get(slot as usize)?
                                                .get("tag")?
                                                .as_str()
                                                .map(|t| t.to_string())
                                        })
                                    } else {
                                        None
                                    };
                                    // The inventory and slot for the check against
                                    // recent sales, read in the pricing task.
                                    let sold_check = if config_clone.sold_median_pricing {
                                        inventory_json.zip(own_slot)
                                    } else {
                                        None
                                    };
                                    if let Some(tag) = lbin_tag {
                                        let buy_price = unit_buy.map(|(buy_price, _)| buy_price);
                                        let ign = ingame_name_listing.clone();
                                        let max_age = config_clone.new_item_max_age_days;
                                        let undercut = config_clone.new_item_lbin_undercut_percent;
                                        let flag = bazaar_flips_paused_ws.clone();
                                        let queue = command_queue_clone.clone();
                                        let tracker = flip_tracker_ws.clone();
                                        tokio::spawn(async move {
                                            let mut list_price = price;
                                            if let Some((lbin, age)) =
                                                frikadellen_baf::new_item_pricing::new_item_lbin(
                                                    &tag, &ign, max_age,
                                                )
                                                .await
                                            {
                                                let floor = buy_price
                                                    .map(frikadellen_baf::new_item_pricing::break_even_price)
                                                    .unwrap_or(0);
                                                list_price = frikadellen_baf::new_item_pricing::undercut_price(
                                                    lbin, undercut, floor,
                                                );
                                                info!(
                                                    "[createAuction] New item {} ({} days old): listing at {} ({}% under lowest BIN {}, floor {}) instead of Coflnet's {}",
                                                    item_name, age, list_price, undercut, lbin, floor, price
                                                );
                                            } else {
                                                if let Some((ctag, rarity)) = &comparable {
                                                    list_price =
                                                        frikadellen_baf::new_item_pricing::raise_to_market(
                                                            price,
                                                            ctag,
                                                            rarity,
                                                            &item_name,
                                                            &ign,
                                                            lbin_rule,
                                                            sold_check.as_ref(),
                                                        )
                                                        .await;
                                                }
                                                list_price =
                                                    frikadellen_baf::new_item_pricing::loss_capped_price(
                                                        list_price,
                                                        loss_cap_buy,
                                                        comparable.as_ref(),
                                                        &item_name,
                                                        &ign,
                                                    )
                                                    .await;
                                            }
                                            let deadline = tokio::time::Instant::now()
                                                + tokio::time::Duration::from_secs(30);
                                            while flag.load(Ordering::Relaxed)
                                                && tokio::time::Instant::now() < deadline
                                            {
                                                sleep(Duration::from_millis(250)).await;
                                            }
                                            sleep(challenge_settle_wait(&tracker, &item_name))
                                                .await;
                                            let list_price = challenge_capped_price(
                                                &tracker, &item_name, list_price,
                                            );
                                            let cmd = CommandType::SellToAuction {
                                                item_name,
                                                starting_bid: list_price,
                                                duration_hours: duration,
                                                item_slot,
                                                item_id,
                                                priced_count: 1,
                                            };
                                            queue.enqueue(cmd, CommandPriority::High, false);
                                        });
                                        continue;
                                    }
                                    // A fresh buy may still be a Coflnet challenge flip
                                    // whose correction is on its way: hold the listing
                                    // until it could have arrived, then price it.
                                    let settle =
                                        challenge_settle_wait(&flip_tracker_ws, &item_name);
                                    // If bazaar flips are paused (AH flip window active), defer
                                    // listing until the window ends so the listing flow does not
                                    // race with ongoing AH purchases.
                                    let paused = bazaar_flips_paused_ws.load(Ordering::Relaxed);
                                    if paused
                                        || !settle.is_zero()
                                        || comparable.is_some()
                                        || loss_cap_buy.is_some()
                                    {
                                        if paused {
                                            info!("[createAuction] AH flip window active — deferring listing until bazaar flips resume");
                                        } else if !settle.is_zero() {
                                            info!(
                                                "[createAuction] Holding \"{}\" {} ms for a possible Coflnet challenge correction",
                                                item_name,
                                                settle.as_millis()
                                            );
                                        }
                                        let flag = bazaar_flips_paused_ws.clone();
                                        let queue = command_queue_clone.clone();
                                        let tracker = flip_tracker_ws.clone();
                                        let ign = ingame_name_listing.clone();
                                        tokio::spawn(async move {
                                            // The lookup runs inside the settle wait.
                                            let lookup = async {
                                                let price = match &comparable {
                                                    Some((ctag, rarity)) => {
                                                        frikadellen_baf::new_item_pricing::raise_to_market(
                                                            price,
                                                            ctag,
                                                            rarity,
                                                            &item_name,
                                                            &ign,
                                                            lbin_rule,
                                                            sold_check.as_ref(),
                                                        )
                                                        .await
                                                    }
                                                    None => price,
                                                };
                                                frikadellen_baf::new_item_pricing::loss_capped_price(
                                                    price,
                                                    loss_cap_buy,
                                                    comparable.as_ref(),
                                                    &item_name,
                                                    &ign,
                                                )
                                                .await
                                            };
                                            let ((), price) = tokio::join!(sleep(settle), lookup);
                                            let deadline = tokio::time::Instant::now()
                                                + tokio::time::Duration::from_secs(30);
                                            while flag.load(Ordering::Relaxed)
                                                && tokio::time::Instant::now() < deadline
                                            {
                                                sleep(Duration::from_millis(250)).await;
                                            }
                                            let starting_bid =
                                                challenge_capped_price(&tracker, &item_name, price);
                                            info!("[createAuction] Deferral complete — enqueueing SellToAuction");
                                            queue.enqueue(
                                                CommandType::SellToAuction {
                                                    item_name,
                                                    starting_bid,
                                                    duration_hours: duration,
                                                    item_slot,
                                                    item_id,
                                                    // COFL createAuction prices ONE item
                                                    priced_count: 1,
                                                },
                                                CommandPriority::High,
                                                false,
                                            );
                                        });
                                    } else {
                                        let starting_bid = challenge_capped_price(
                                            &flip_tracker_ws,
                                            &item_name,
                                            price,
                                        );
                                        command_queue_clone.enqueue(
                                            CommandType::SellToAuction {
                                                item_name,
                                                starting_bid,
                                                duration_hours: duration,
                                                item_slot,
                                                item_id,
                                                // COFL createAuction prices ONE item
                                                priced_count: 1,
                                            },
                                            CommandPriority::High,
                                            false,
                                        );
                                    }
                                }
                                _ => {
                                    warn!("createAuction missing required fields (itemName, price, duration): {}", data);
                                }
                            }
                        }
                        Err(e) => {
                            error!("Failed to parse createAuction JSON: {}", e);
                        }
                    }
                }
                CoflEvent::Trade(data) => {
                    debug!("Processing trade request");
                    // Parse trade data to get player name
                    if let Ok(trade_data) = serde_json::from_str::<serde_json::Value>(&data) {
                        if let Some(player) = trade_data.get("playerName").and_then(|v| v.as_str())
                        {
                            command_queue_clone.enqueue(
                                CommandType::AcceptTrade {
                                    player_name: player.to_string(),
                                },
                                CommandPriority::High,
                                false,
                            );
                        } else {
                            warn!("Failed to parse trade data: {}", data);
                        }
                    }
                }
                CoflEvent::RunSequence(data) => {
                    debug!("Received runSequence: {}", data);
                    warn!("runSequence is not yet fully implemented");
                }
                CoflEvent::Countdown => {
                    // Listings and claims wait for the burst it announces,
                    // with or without bazaar flipping (see the queue's hold).
                    frikadellen_baf::stealth::note_ah_countdown();
                    // COFL sends this ~10 seconds before AH flips arrive.
                    // Matching TypeScript bazaarFlipPauser.ts: pause bazaar flips for 20 seconds
                    // when both AH flips and bazaar flips are enabled.
                    // Relaxed ordering is fine here — these are simple toggle flags where
                    // eventual visibility across threads is sufficient.
                    // Only relevant when BOTH AH and bazaar flips are enabled — if
                    // bazaar is off there's nothing to pause, so don't print/churn.
                    if enable_bazaar_flips_ws.load(Ordering::Relaxed)
                        && enable_ah_flips_ws.load(Ordering::Relaxed)
                    {
                        // Always (re)extend the pause window, by a random 25-55 s
                        // rather than a fixed 20 s: a fixed resume put half of all
                        // Manage Orders visits at :25-:29 of every minute. Rapid
                        // repeated countdowns just push the deadline out.
                        let now_ms = frikadellen_baf::stealth::now_unix_ms();
                        let deadline = now_ms + frikadellen_baf::stealth::draw_countdown_pause_ms();
                        bazaar_pause_until_ws.fetch_max(deadline, Ordering::Relaxed);

                        let flag = bazaar_flips_paused_ws.clone();
                        // Manage Orders stops here so the bot is free for AH flips;
                        // every other workflow finishes (see yields_to_ah_countdown).
                        let current_state = bot_client_for_ws.state();
                        // A bazaar claim already clicked is left to finish: it takes
                        // about a second, and cutting it off can leave the order
                        // unclaimed.
                        let claiming_order = current_state
                            == frikadellen_baf::types::BotState::ManagingOrders
                            && bot_client_for_ws.is_order_click_in_flight();
                        // Any other Manage Orders step is cut off only at a settled
                        // point, never between a click and the window it asks for
                        // (checked last: it switches the state itself). Its window
                        // stays tracked, so the leftover-window closer, or the next
                        // command's SafeClose, sends the real ContainerClose. It
                        // used to be forgotten here, and the next command went out
                        // with a container still open.
                        if current_state.yields_to_ah_countdown()
                            && !claiming_order
                            && bot_client_for_ws.try_yield_manage_orders()
                        {
                            debug!("[BazaarFlips] AH countdown: Manage Orders stopped");
                        } else {
                            debug!(
                                "[BazaarFlips] AH countdown: leaving {:?} to finish",
                                current_state
                            );
                        }

                        // Only the unpaused→paused transition prints and spawns the
                        // single resume watcher; later countdowns are silent no-ops
                        // that merely extended the deadline above.
                        if flag
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                            .is_ok()
                        {
                            let baf_msg =
                                "§f[§4BAF§f]: §c⚡ AH Flips incoming — pausing bazaar".to_string();
                            print_mc_chat(&baf_msg);
                            let _ = chat_tx_ws.send(baf_msg);
                            let chat_tx_resume = chat_tx_ws.clone();
                            let command_queue_resume = command_queue_clone.clone();
                            let enable_bz_resume = enable_bazaar_flips_ws.clone();
                            let pause_until = bazaar_pause_until_ws.clone();
                            let tracker_resume = bazaar_tracker_ws.clone();
                            tokio::spawn(async move {
                                // Sleep until the (possibly-extended) deadline passes,
                                // and until the burst has been quiet for a few seconds:
                                // resume = max(countdown deadline, last flip + 3-20 s).
                                // Re-checked every second at most, because flips keep
                                // arriving while this waits.
                                let paused_at = now_ms;
                                let quiet_ms = frikadellen_baf::stealth::draw_post_flip_quiet_ms();
                                loop {
                                    let now = frikadellen_baf::stealth::now_unix_ms();
                                    let until = frikadellen_baf::stealth::bazaar_resume_at_ms(
                                        pause_until.load(Ordering::Relaxed),
                                        paused_at,
                                        frikadellen_baf::stealth::last_ah_flip_ms(),
                                        quiet_ms,
                                    );
                                    if now >= until {
                                        break;
                                    }
                                    sleep(Duration::from_millis((until - now).min(1_000))).await;
                                }
                                flag.store(false, Ordering::Relaxed);
                                frikadellen_baf::stealth::note_bazaar_resumed();
                                let baf_msg = "§f[§4BAF§f]: §aBazaar flips resumed".to_string();
                                print_mc_chat(&baf_msg);
                                let _ = chat_tx_resume.send(baf_msg);
                                info!("[BazaarFlips] Bazaar flips resumed after AH flip window");
                                // Never visit Manage Orders at the resume instant.
                                let visit_delay =
                                    frikadellen_baf::stealth::draw_order_visit_delay_secs();
                                sleep(Duration::from_secs(visit_delay)).await;
                                if flag.load(Ordering::Relaxed) {
                                    debug!("[BazaarFlips] Paused again before the deferred ManageOrders — the next resume queues it");
                                } else if !enable_bz_resume.load(Ordering::Relaxed) {
                                    info!("[BazaarFlips] Not queuing deferred ManageOrders — bazaar flips disabled");
                                } else if !tracker_resume.order_visit_due() {
                                    debug!("[BazaarFlips] Orders checked recently and nothing filled — no ManageOrders after AH flip window");
                                } else if !command_queue_resume.has_manage_orders() {
                                    info!("[BazaarFlips] Queuing deferred ManageOrders after AH flip window");
                                    command_queue_resume.enqueue(
                                        CommandType::ManageOrders {
                                            cancel_open: false,
                                            target_item: None,
                                        },
                                        CommandPriority::Normal,
                                        false,
                                    );
                                }
                            });
                        }
                    }
                }
                CoflEvent::CollectAuctions => {
                    // COFL detected sold/expired auctions to collect. Claim them
                    // proactively so AH slots free up (→ can list → frees inventory
                    // → keeps buying) instead of waiting for the periodic sweep.
                    if !command_queue_clone.has_claim_sold() {
                        info!("[CollectAuctions] COFL signalled sold auctions — queuing ClaimSold");
                        // Not interruptible, see ItemSold.
                        command_queue_clone.enqueue(
                            CommandType::ClaimSoldItem,
                            CommandPriority::High,
                            false,
                        );
                    }
                }
                CoflEvent::LicenseList { entries, page: _ } => {
                    // Auto-detect the license index for the current account's IGN.
                    // We searched by `/cofl licenses list <current_ign>`, so the
                    // response contains entries with global license indices.
                    // Look for any non-NONE license matching the current IGN first,
                    // then fall back to any known IGN.
                    let current_ign = &ingame_name_ws;
                    if let Some((found_ign, global_idx, tier)) =
                        entries.iter().find(|(name, _, tier)| {
                            name.eq_ignore_ascii_case(current_ign)
                                && !tier.eq_ignore_ascii_case("NONE")
                        })
                    {
                        info!(
                            "[LicenseDetect] Found {} license index {} for '{}' ",
                            tier, global_idx, found_ign
                        );
                        detected_cofl_license_ws.store(*global_idx, Ordering::Relaxed);
                    } else if let Some((found_ign, global_idx, tier)) =
                        entries.iter().find(|(name, _, tier)| {
                            // Check all configured IGNs as a fallback
                            ingame_names_ws
                                .iter()
                                .any(|ign| name.eq_ignore_ascii_case(ign))
                                && !tier.eq_ignore_ascii_case("NONE")
                        })
                    {
                        info!(
                            "[LicenseDetect] Found {} license index {} for '{}' (other account)",
                            tier, global_idx, found_ign
                        );
                        detected_cofl_license_ws.store(*global_idx, Ordering::Relaxed);
                    } else if let Some((found_ign, _, _)) = entries
                        .iter()
                        .find(|(name, _, _)| name.eq_ignore_ascii_case(current_ign))
                    {
                        info!("[LicenseDetect] Found '{}' but only has NONE licenses — no transfer needed", found_ign);
                    } else {
                        // No active license found for any configured IGN — set the
                        // default account so the user's subscription tier is applied.
                        if !license_default_sent_ws.load(Ordering::Relaxed) {
                            license_default_sent_ws.store(true, Ordering::Relaxed);
                            let ws = ws_client_clone.clone();
                            let ign = ingame_name_ws.clone();
                            let chat_tx = chat_tx_ws.clone();
                            info!("[LicenseDetect] No active license for any configured IGN — sending /cofl license default {}", ign);
                            let baf_msg = format!(
                                "§f[§4BAF§f]: §eNo license found — setting §b{}§e as default account...",
                                ign
                            );
                            print_mc_chat(&baf_msg);
                            let _ = chat_tx.send(baf_msg);
                            tokio::spawn(async move {
                                if let Err(e) = ws.set_default_license(&ign).await {
                                    warn!("[LicenseDefault] Failed to set default license: {}", e);
                                }
                            });
                        } else {
                            info!("[LicenseDetect] No license entries matched but license already handled");
                        }
                    }
                }
                CoflEvent::ListInstructions(v) => {
                    if let Some(items) = v.get("items").and_then(|i| i.as_array()) {
                        if !items.is_empty() {
                            print_mc_chat("§f[§4BAF§f]: §a--- Items to list ---");
                            for it in items {
                                let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("?");
                                let item_id = it.get("id").and_then(|x| x.as_str()).unwrap_or("");
                                let clean = frikadellen_baf::utils::remove_minecraft_colors(name);
                                let (blk_finder, blk_profit) =
                                    tracked_finder_profit(&flip_tracker_ws, name);
                                if let Some(reason) = config_clone.relist_block_reason(
                                    (!item_id.is_empty()).then_some(item_id),
                                    blk_finder.as_deref(),
                                    blk_profit,
                                ) {
                                    print_mc_chat(&format!(
                                        "§f[§4BAF§f]: §eWon't list §f{}§e — {}",
                                        clean, reason
                                    ));
                                    continue;
                                }
                                let list_at =
                                    it.get("listAt").and_then(|x| x.as_u64()).unwrap_or(0);
                                print_mc_chat(&format!(
                                    "§f[§4BAF§f]: §e{} §7→ §a{} coins",
                                    clean, list_at
                                ));
                            }
                            print_mc_chat("§f[§4BAF§f]: §a--- Listing now ---");
                        }
                        let queue_clone = command_queue_clone.clone();
                        let dur = config_clone.auction_duration_hours;
                        for it in items {
                            let name = match it.get("name").and_then(|x| x.as_str()) {
                                Some(n) => n.to_string(),
                                None => continue,
                            };
                            let item_id = it.get("id").and_then(|x| x.as_str()).unwrap_or("");
                            let (blk_finder, blk_profit) =
                                tracked_finder_profit(&flip_tracker_ws, &name);
                            if let Some(reason) = config_clone.relist_block_reason(
                                (!item_id.is_empty()).then_some(item_id),
                                blk_finder.as_deref(),
                                blk_profit,
                            ) {
                                info!("[FinderList] Skipping \"{}\" — {}", name, reason);
                                continue;
                            }
                            let list_at = it.get("listAt").and_then(|x| x.as_u64()).unwrap_or(0);
                            if list_at == 0 {
                                continue;
                            }
                            let clean = frikadellen_baf::utils::remove_minecraft_colors(&name);
                            queue_clone.enqueue(
                                frikadellen_baf::types::CommandType::SellToAuction {
                                    item_name: clean,
                                    starting_bid: list_at,
                                    duration_hours: dur,
                                    item_slot: None,
                                    item_id: None,
                                    priced_count: frikadellen_baf::types::list_instruction_count(
                                        it,
                                    ),
                                },
                                frikadellen_baf::types::CommandPriority::Normal,
                                false,
                            );
                        }
                    }
                    if let Some(skipped) = v.get("skipped").and_then(|s| s.as_array()) {
                        for s in skipped {
                            let name = s.get("name").and_then(|x| x.as_str()).unwrap_or("?");
                            let reason = s
                                .get("reason")
                                .and_then(|x| x.as_str())
                                .unwrap_or("unpriceable");
                            let clean = frikadellen_baf::utils::remove_minecraft_colors(name);
                            print_mc_chat(&format!(
                                "§f[§4BAF§f]: §cWon't list §f{}§c — {}",
                                clean, reason
                            ));
                        }
                    }
                }
            }
        }

        warn!("WebSocket event loop ended");
    });

    // Spawn command processor
    let command_queue_processor = command_queue.clone();
    let bot_client_clone = bot_client.clone();
    let bazaar_flips_paused_proc = bazaar_flips_paused.clone();
    let bazaar_tracker_proc = bazaar_tracker.clone();
    let macro_paused_proc = macro_paused.clone();
    let command_delay_ms = config.command_delay_ms;
    let auction_listing_delay_ms = config.auction_listing_delay_ms;
    let chat_tx_proc = chat_tx.clone();
    let ws_client_proc = ws_client.clone();
    let bot_client_proc_inv = bot_client.clone();
    let queue_task = tokio::spawn(async move {
        use frikadellen_baf::types::BotState;
        // Debounce: avoid requesting sellinventory too frequently when inventory is full
        let mut last_sellinventory_request = Instant::now() - Duration::from_secs(300);
        // Debounce: as a last resort when the inventory stays full (typically with
        // bazaar-bought items the bot can't re-list), force a bazaar
        // "Sell Inventory Now" to instantly sell everything sellable and free
        // space, breaking the full-inventory deadlock.
        let mut last_instasell_clear = Instant::now() - Duration::from_secs(300);
        const FORCE_INSTASELL_SECS: u64 = 90;
        // Track how long the bot has been continuously in selling mode so we can
        // periodically force-clear the inventory_full flag (it may be stale if no
        // ContainerSetContent packets arrive while the bot is idle).
        let mut selling_mode_since: Option<Instant> = None;
        const SELLING_MODE_RECHECK_SECS: u64 = 30;
        loop {
            // When macro is paused via web panel, skip command processing entirely.
            if macro_paused_proc.load(Ordering::Relaxed) {
                sleep(Duration::from_millis(500)).await;
                continue;
            }

            // Register for notification BEFORE checking the queue.  This
            // prevents a race where a command is enqueued between
            // start_current() returning None and the await: the stored
            // permit from notify_one() will make `notified` resolve
            // immediately.
            let notified = command_queue_processor.notified();
            tokio::pin!(notified);

            // Short in-session pause (see the scheduler near the rest breaks):
            // only AH buys and chat go out, everything else waits in the queue.
            // `peek` also drops bazaar recommendations that went stale meanwhile.
            if frikadellen_baf::stealth::micro_pause_active()
                && !bot_client_clone.is_startup_in_progress()
                && command_queue_processor
                    .peek()
                    .is_some_and(|c| !runs_during_short_pause(&c.command_type))
            {
                let _ = tokio::time::timeout(Duration::from_millis(500), &mut notified).await;
                continue;
            }

            // Process commands from queue
            if let Some(cmd) = command_queue_processor.start_current() {
                debug!("Processing command: {:?}", cmd.command_type);

                // In Limbo (and the lobby after it) no SkyBlock command works:
                // only the way back goes out. Coflnet and the periodic checks
                // ask again for what is dropped here.
                if !runs_in_limbo(&cmd.command_type) && bot_client_clone.in_limbo() {
                    info!(
                        "[Queue] In Limbo, not on SkyBlock — dropping {}",
                        cmd.command_type.display_name()
                    );
                    command_queue_processor.complete_current();
                    rest_unless_critical(&command_queue_processor, 50).await;
                    continue;
                }

                // During startup, only allow startup-essential commands through.
                // All other commands are deferred until startup completes to avoid
                // sending chat commands (e.g. /ah, /bz) while still in the lobby.
                if bot_client_clone.is_startup_in_progress() {
                    let is_startup_cmd = matches!(
                        cmd.command_type,
                        frikadellen_baf::types::CommandType::CheckCookie
                            | frikadellen_baf::types::CommandType::ManageOrders { .. }
                            | frikadellen_baf::types::CommandType::ClaimSoldItem
                            | frikadellen_baf::types::CommandType::ClaimPurchasedItem
                    );
                    if !is_startup_cmd {
                        debug!(
                            "[Queue] Deferring non-startup command during startup: {:?}",
                            cmd.command_type
                        );
                        command_queue_processor.complete_current();
                        rest_unless_critical(&command_queue_processor, 250).await;
                        continue;
                    }
                }

                // During AH pause, drop incoming bazaar buy orders and defer
                // ManageOrders — they will be re-queued when bazaar flips resume.
                // The login bazaar cleanup must run even while AH flips arrive
                // (it already holds back all but huge ones).
                // The pre-break pass runs during it too, and then no BUY order
                // may go up any more: it would stay open while offline.
                let buy_before_break = matches!(
                    cmd.command_type,
                    frikadellen_baf::types::CommandType::BazaarBuyOrder { .. }
                ) && frikadellen_baf::bazaar_cleanup::PRE_BREAK
                    .load(Ordering::Relaxed);
                if buy_before_break
                    || should_drop_bazaar_command_during_ah_pause(
                        &cmd.command_type,
                        bazaar_flips_paused_proc.load(Ordering::Relaxed)
                            && !frikadellen_baf::bazaar_cleanup::ignores_ah_window(),
                        bot_client_clone.is_inventory_full(),
                    )
                {
                    if matches!(
                        cmd.command_type,
                        frikadellen_baf::types::CommandType::ManageOrders { .. }
                    ) {
                        info!("[Queue] Deferring ManageOrders — AH flip window active, will re-queue on resume");
                        let baf_msg = "§f[§4BAF§f]: §e⏸ Order management deferred — AH flips incoming, will resume after".to_string();
                        print_mc_chat(&baf_msg);
                        let _ = chat_tx_proc.send(baf_msg);
                    } else {
                        debug!(
                            "[Queue] Dropping bazaar command {:?} — AH flip window active",
                            cmd.command_type
                        );
                    }
                    command_queue_processor.complete_current();
                    rest_unless_critical(&command_queue_processor, 50).await;
                    continue;
                }

                // Keep listings, claims and auction cancels out of the AH flip
                // window (countdown → pause end, about :08-:28): 60% of flips
                // land at :18-:22, and these flows can't be interrupted by a
                // buy (a listing takes ~5.4 s). They wait for the window to end;
                // a buy that arrives meanwhile goes first. They also wait out
                // the 5 s after any AH flip (flips cluster) and the
                // 20 s after a countdown when bazaar flipping is off. A listing
                // also doesn't start in the last 9 s before a countdown: it is
                // never cut off, so it would still run when the flips arrive.
                let is_listing = matches!(
                    cmd.command_type,
                    frikadellen_baf::types::CommandType::SellToAuction { .. }
                );
                let ah_window = || {
                    bazaar_flips_paused_proc.load(Ordering::Relaxed)
                        || frikadellen_baf::stealth::ah_flip_likely_now()
                        || (is_listing && frikadellen_baf::stealth::countdown_due_now())
                };
                if holds_for_ah_flip_window(&cmd.command_type)
                    && ah_window()
                    && !bot_client_clone.is_inventory_full()
                    && !bot_client_clone.is_startup_in_progress()
                {
                    let held_at = std::time::Instant::now();
                    debug!(
                        "[Queue] Holding {:?} until the AH flip window ends",
                        cmd.command_type
                    );
                    while ah_window()
                        && !command_queue_processor.critical_queued()
                        && held_at.elapsed() < Duration::from_secs(AH_WINDOW_HOLD_MAX_SECS)
                    {
                        let woke = command_queue_processor.notified();
                        tokio::pin!(woke);
                        tokio::select! {
                            _ = sleep(Duration::from_millis(100)) => {}
                            _ = &mut woke => {}
                        }
                    }
                    if command_queue_processor.critical_queued() {
                        debug!(
                            "[Queue] Buy queued — {:?} goes back behind it",
                            cmd.command_type
                        );
                        command_queue_processor.requeue_current_behind_buys();
                        continue;
                    }
                }

                // Skip SellToAuction commands when the auction house is at the
                // listing limit — avoids the repeated /ah → "Maximum auction count
                // reached" → idle → next SellToAuction spam loop.
                if matches!(
                    cmd.command_type,
                    frikadellen_baf::types::CommandType::SellToAuction { .. }
                ) && bot_client_clone.is_auction_at_limit()
                {
                    debug!(
                        "[Queue] Dropping SellToAuction — auction limit reached: {:?}",
                        cmd.command_type
                    );
                    if let frikadellen_baf::types::CommandType::SellToAuction {
                        item_name,
                        starting_bid,
                        duration_hours,
                        item_id,
                        priced_count,
                        ..
                    } = &cmd.command_type
                    {
                        if *priced_count <= 1 {
                            frikadellen_baf::ah_slot_swap::note_waiting(
                                item_name,
                                *starting_bid,
                                *duration_hours,
                                item_id.clone(),
                            );
                        }
                    }
                    command_queue_processor.complete_current();
                    rest_unless_critical(&command_queue_processor, 50).await;
                    continue;
                }

                // Full inventory "selling mode": when inventory is full, only
                // allow commands that free up space (AH listings, bazaar sells,
                // order management, claims of SOLD items).  Everything else —
                // including ClaimPurchasedItem (which adds items) — is dropped so
                // the bot focuses exclusively on selling until there's space again.
                if bot_client_clone.is_inventory_full() {
                    // Track how long we've been in selling mode.  If the
                    // inventory_full flag has been set for > SELLING_MODE_RECHECK_SECS
                    // without any sell command executing, force-clear it so the
                    // bot rechecks actual inventory state instead of staying
                    // stuck dropping commands indefinitely.
                    let since = selling_mode_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > Duration::from_secs(SELLING_MODE_RECHECK_SECS) {
                        info!("[SellingMode] Inventory full for >{}s — force-clearing flag to recheck", SELLING_MODE_RECHECK_SECS);
                        bot_client_clone.clear_inventory_full();
                        selling_mode_since = None;
                        // Re-check immediately — if inventory is truly full the
                        // cached slot count in is_inventory_full() will re-confirm.
                        if bot_client_clone.is_inventory_full() {
                            // Still full after recheck — restart the timer
                            selling_mode_since = Some(Instant::now());
                        }
                    }
                } else {
                    // Not in selling mode — reset the timer
                    selling_mode_since = None;
                }
                if bot_client_clone.is_inventory_full() {
                    let is_selling_cmd = matches!(
                        cmd.command_type,
                        frikadellen_baf::types::CommandType::SellToAuction { .. }
                            | frikadellen_baf::types::CommandType::BazaarSellOrder { .. }
                            | frikadellen_baf::types::CommandType::ManageOrders { .. }
                            | frikadellen_baf::types::CommandType::ClaimSoldItem
                            | frikadellen_baf::types::CommandType::SellInventoryBz
                            | frikadellen_baf::types::CommandType::CancelAuction { .. }
                    );
                    if !is_selling_cmd {
                        debug!(
                            "[Queue] Dropping {:?} — inventory full (selling mode)",
                            cmd.command_type
                        );
                        // Proactively request /cofl sellinventory to get sell
                        // recommendations (especially bazaar) when inventory is full.
                        // Debounce to avoid spamming COFL — 60s between requests.
                        if last_sellinventory_request.elapsed() > Duration::from_secs(60) {
                            last_sellinventory_request = Instant::now();
                            let ws = ws_client_proc.clone();
                            let inv_client = bot_client_proc_inv.clone();
                            tokio::spawn(async move {
                                // Upload inventory first
                                if let Some(inv_json) = inv_client.get_cached_inventory_json() {
                                    let upload_msg = serde_json::json!({
                                        "type": "uploadInventory",
                                        "data": inv_json
                                    })
                                    .to_string();
                                    let _ = ws.send_message(&upload_msg).await;
                                    // Let COFL ingest the uploaded inventory before selling.
                                    tokio::time::sleep(tokio::time::Duration::from_millis(600))
                                        .await;
                                }
                                let msg = serde_json::json!({
                                    "type": "sellinventory",
                                    "data": serde_json::to_string("").unwrap_or_default()
                                })
                                .to_string();
                                if let Err(e) = ws.send_message(&msg).await {
                                    tracing::warn!(
                                        "[SellingMode] Failed to request sellinventory: {}",
                                        e
                                    );
                                } else {
                                    tracing::info!("[SellingMode] Auto-requested sellinventory (inventory full)");
                                }
                            });
                        }
                        command_queue_processor.complete_current();
                        // When inventory is full, also ensure ManageOrders is queued
                        // to collect filled SELL orders (which yield coins, not items)
                        // and free up bazaar order slots.
                        if !command_queue_processor.has_manage_orders() {
                            command_queue_processor.enqueue(
                                frikadellen_baf::types::CommandType::ManageOrders {
                                    cancel_open: false,
                                    target_item: None,
                                },
                                frikadellen_baf::types::CommandPriority::High,
                                false,
                            );
                        }
                        // Last-resort space recovery: if the inventory has stayed
                        // full (the COFL sellinventory / sell-order route isn't
                        // clearing it — common with bazaar-bought items the bot
                        // can't re-list), force a bazaar "Sell Inventory Now" to
                        // instantly sell everything sellable and free space.
                        if last_instasell_clear.elapsed()
                            > Duration::from_secs(FORCE_INSTASELL_SECS)
                        {
                            last_instasell_clear = Instant::now();
                            warn!("[SellingMode] Inventory still full — forcing bazaar Sell-Inventory-Now to free space");
                            let baf_msg = "§f[§4BAF§f]: §e📦 Inventory full — instantly selling inventory on bazaar to free space".to_string();
                            print_mc_chat(&baf_msg);
                            let _ = chat_tx_proc.send(baf_msg);
                            command_queue_processor.enqueue(
                                frikadellen_baf::types::CommandType::SellInventoryBz,
                                frikadellen_baf::types::CommandPriority::High,
                                false,
                            );
                        }
                        rest_unless_critical(&command_queue_processor, 50).await;
                        continue;
                    }
                }

                // When inventory is near full (≤4 empty slots), skip claiming
                // purchased items to keep space available for selling.  The
                // purchases are safe in the AH collect bin and will be claimed
                // once inventory drains.
                if matches!(
                    cmd.command_type,
                    frikadellen_baf::types::CommandType::ClaimPurchasedItem
                ) && bot_client_clone.is_inventory_near_full()
                {
                    debug!("[Queue] Deferring ClaimPurchasedItem — inventory near full, prioritizing selling");
                    command_queue_processor.complete_current();
                    rest_unless_critical(&command_queue_processor, 50).await;
                    continue;
                }

                // A SELL order without a free order slot, or for a small part of
                // a lot that is still filling, waits in bazaar_sell_hold instead
                // of walking the whole GUI for a refusal or a tiny offer.
                if let frikadellen_baf::types::CommandType::BazaarSellOrder {
                    item_name,
                    item_tag,
                    price_per_unit,
                    ..
                } = &cmd.command_type
                {
                    if frikadellen_baf::bazaar_pricing::never_sell(item_name, item_tag.as_deref()) {
                        info!(
                            "[BzNeverSell] {} is on bazaar_never_sell_items — not offered",
                            item_name
                        );
                        command_queue_processor.complete_current();
                        rest_unless_critical(&command_queue_processor, 50).await;
                        continue;
                    }
                    if frikadellen_baf::bazaar_sell_hold::intercept(
                        item_name,
                        item_tag.as_deref(),
                        *price_per_unit,
                        bot_client_clone.get_cached_inventory_json().as_deref(),
                        &bazaar_tracker_proc,
                        bazaar_sells_need_room(&bot_client_clone),
                    ) {
                        command_queue_processor.complete_current();
                        rest_unless_critical(&command_queue_processor, 50).await;
                        continue;
                    }
                }

                // Skip BUY bazaar orders when the bazaar order limit is reached.
                if matches!(
                    cmd.command_type,
                    frikadellen_baf::types::CommandType::BazaarBuyOrder { .. }
                ) && bot_client_clone.is_bazaar_at_limit()
                {
                    debug!(
                        "[Queue] Dropping BUY bazaar order — bazaar limit reached: {:?}",
                        cmd.command_type
                    );
                    command_queue_processor.complete_current();
                    rest_unless_critical(&command_queue_processor, 50).await;
                    continue;
                }

                // Skip SellToAuction when the auction slot is blocked (stuck item).
                // A ClaimSold / ManageOrders cycle will clear the flag.
                if matches!(
                    cmd.command_type,
                    frikadellen_baf::types::CommandType::SellToAuction { .. }
                ) && bot_client_clone.is_auction_slot_blocked()
                {
                    warn!(
                        "[Queue] Dropping SellToAuction — auction slot blocked (stuck item): {:?}",
                        cmd.command_type
                    );
                    command_queue_processor.complete_current();
                    rest_unless_critical(&command_queue_processor, 50).await;
                    continue;
                }

                // A panel cancel or listing of this item (a script's
                // too) goes before Coflnet's own listing of it: that one waits
                // for the hold to end, then runs if the item is still here.
                if let frikadellen_baf::types::CommandType::SellToAuction {
                    item_name,
                    item_slot,
                    item_id,
                    ..
                } = &cmd.command_type
                {
                    use frikadellen_baf::listing_guard as guard;
                    if cmd.priority == frikadellen_baf::types::CommandPriority::Critical {
                        guard::note_panel_listing(item_name, item_id.as_deref());
                    } else if let Some(left) = guard::hold_left(item_name, item_id.as_deref()) {
                        info!(
                            "[Queue] Holding the listing of \"{}\" for {}s — the panel cancelled or is listing it",
                            item_name,
                            left.as_secs()
                        );
                        if guard::start_deferral(item_name, item_id.as_deref()) {
                            let (name, slot, id) = (item_name.clone(), *item_slot, item_id.clone());
                            let held_cmd = cmd.clone();
                            let queue = command_queue_processor.clone();
                            let bot = bot_client_clone.clone();
                            tokio::spawn(async move {
                                while let Some(left) = guard::hold_left(&name, id.as_deref()) {
                                    sleep(left + Duration::from_millis(100)).await;
                                }
                                guard::end_deferral(&name, id.as_deref());
                                let gone = bot.get_cached_inventory_json().is_some_and(|inv| {
                                    guard::resolve_listing(
                                        &guard::held_items(&inv),
                                        &name,
                                        slot,
                                        id.as_deref(),
                                    )
                                    .is_none()
                                });
                                if gone {
                                    info!("[Queue] Held listing of \"{}\" dropped — it left the inventory", name);
                                    return;
                                }
                                info!("[Queue] Panel hold over — listing \"{}\"", name);
                                queue.enqueue(
                                    held_cmd.command_type,
                                    held_cmd.priority,
                                    held_cmd.interruptible,
                                );
                            });
                        }
                        command_queue_processor.complete_current();
                        rest_unless_critical(&command_queue_processor, 50).await;
                        continue;
                    }
                }

                // Send command to bot for execution
                let mut dispatched_seq = None;
                if let Err(e) = bot_client_clone.send_command(cmd.clone()) {
                    warn!("Failed to send command to bot: {}", e);
                } else {
                    dispatched_seq = Some(bot_client_clone.dispatched_commands());
                }
                let never_busy_settle =
                    frikadellen_baf::state::command_queue::never_busy_settle(&cmd.command_type);

                // Per-command-type timeout: how long to wait for the bot to leave the
                // busy state before declaring it stuck and forcing a reset.
                let timeout_secs: u64 = match cmd.command_type {
                    frikadellen_baf::types::CommandType::ClaimPurchasedItem
                    | frikadellen_baf::types::CommandType::ClaimSoldItem
                    | frikadellen_baf::types::CommandType::CheckCookie => 60,
                    // ManageOrders processes ONE order per cycle with a 10s
                    // internal deadline; keep external timeout just above.
                    frikadellen_baf::types::CommandType::ManageOrders { .. } => 15,
                    frikadellen_baf::types::CommandType::BazaarBuyOrder { .. }
                    | frikadellen_baf::types::CommandType::BazaarSellOrder { .. } => 20,
                    frikadellen_baf::types::CommandType::SellToAuction { .. } => 15,
                    frikadellen_baf::types::CommandType::PurchaseAuction { ref flip } => {
                        purchase_timeout_secs(flip.purchase_at_ms, now_ms())
                    }
                    _ => 10,
                };

                // Poll until the bot returns to an allows_commands() state or we hit the
                // per-type timeout. A single loop replaces the previous per-type if/else chain.
                let deadline =
                    std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
                let mut interrupted = false;
                // The bot stays Idle for up to WINDOW_CLOSE_DELAY_MS (150 ms) after
                // picking a command up when it first has to close a stale window,
                // so "Idle" right after sending does NOT mean the command finished.
                // The old 250 ms poll hid that by luck; at 25 ms it would declare the
                // command done and dispatch the next one into the same GUI flow,
                // which is the overlapping-window click pattern Watchdog bans
                // (#01E34397). Trust Idle only once the bot has been seen busy, or
                // after the old 250 ms for commands that never go busy (SendChat).
                let sent_at = std::time::Instant::now();
                let mut seen_busy = false;
                loop {
                    // 25 ms, not 250: a Critical buy queued mid-command waited up
                    // to a full poll period before this loop re-checked state or
                    // preemption (part of the 22% of buys >100 ms to /viewauction).
                    // Also wake the moment something is queued, so a Critical
                    // buy preempts an interruptible command without waiting
                    // out the rest of the 25 ms tick.
                    {
                        let woke = command_queue_processor.notified();
                        tokio::pin!(woke);
                        if !command_queue_processor.critical_queued() {
                            tokio::select! {
                                _ = sleep(Duration::from_millis(25)) => {}
                                _ = &mut woke => {}
                            }
                        } else {
                            // A buy is waiting: re-check every 2 ms. This used
                            // to skip the await entirely and spin a core at
                            // 100% until the running command ended, adding
                            // jitter to the buy in progress.
                            sleep(Duration::from_millis(2)).await;
                        }
                    }
                    // Read before the state: once execute_command has returned,
                    // every state change it makes is already visible below.
                    let executed_since =
                        dispatched_seq.and_then(|seq| bot_client_clone.executed_since(seq));
                    let idle = bot_client_clone.state().allows_commands();
                    seen_busy |= !idle;
                    // A buy is waiting and this command never went busy: once
                    // the bot task has finished it (its SafeClose wait included)
                    // it is done. A chat line or a skipped order no longer holds
                    // the buy for the full 250 ms.
                    let done_early = !seen_busy
                        && command_queue_processor.critical_queued()
                        && frikadellen_baf::state::command_queue::never_busy_done(
                            never_busy_settle,
                            executed_since,
                        );
                    let finished = idle
                        && (seen_busy
                            || done_early
                            || sent_at.elapsed() >= Duration::from_millis(250));
                    if finished || std::time::Instant::now() >= deadline {
                        break;
                    }

                    // Check if a higher-priority command is waiting and the
                    // current command is interruptible.  This lets AH flips
                    // (Critical priority) preempt bazaar operations. Only AH buys
                    // interrupt a bazaar order: a listing, claim or /tip used to
                    // cut it off too, mostly for nothing.
                    // Every ManageOrders type (collect-only, the login cleanup's
                    // targeted cancels, cancel_open) gives way to AH buys, and
                    // only to those: yielding to bazaar sells or listings would
                    // starve the claims. It yields only at a settled point, never
                    // between an order click (or its /bz) and the window that
                    // click asks for; that wait is bounded (ORDER_CLICK_SETTLE_MAX_MS).
                    let manage_orders = matches!(
                        cmd.command_type,
                        frikadellen_baf::types::CommandType::ManageOrders { .. }
                    );
                    let bazaar_order = matches!(
                        cmd.command_type,
                        frikadellen_baf::types::CommandType::BazaarBuyOrder { .. }
                            | frikadellen_baf::types::CommandType::BazaarSellOrder { .. }
                    );
                    let interruptible = if manage_orders || bazaar_order {
                        command_queue_processor.critical_queued()
                    } else {
                        cmd.interruptible
                    };
                    if interruptible {
                        if let Some(next) = command_queue_processor.peek_queued() {
                            // A cancel from the panel is Critical as well: a buy
                            // goes first all the same.
                            if manage_orders || next.priority < cmd.priority {
                                if manage_orders {
                                    // Not settled yet: look again in 2 ms.
                                    if !bot_client_clone.try_yield_manage_orders() {
                                        continue;
                                    }
                                } else {
                                    bot_client_clone.set_state(BotState::Idle);
                                }
                                warn!(
                                    "[Queue] Interrupting {:?} ({:?}) for higher-priority {:?} ({:?})",
                                    cmd.command_type, cmd.priority,
                                    next.command_type, next.priority,
                                );
                                interrupted = true;
                                break;
                            }
                        }
                    }
                }

                // Safety reset: if the bot is still in a busy state after the timeout,
                // force it back to Idle so the queue can continue.
                if !interrupted && !bot_client_clone.state().allows_commands() {
                    warn!(
                        "[Queue] Command {:?} timed out after {}s — forcing Idle",
                        cmd.command_type, timeout_secs
                    );
                    bot_client_clone.set_state(BotState::Idle);
                }

                command_queue_processor.complete_current();

                // Wait the configurable inter-command delay so Hypixel interactions
                // don't run back-to-back.  Skip the delay when we interrupted for an
                // AH flip so it is picked up immediately.
                // Use a longer delay after auction listings to prevent "Sending packets too fast" kicks.
                // The rest is cut short the moment a Critical buy is queued: it was
                // unconditional, so a flip arriving after a listing sat up to 800 ms.
                // The rest is log-normal around the configured value (0.6×-3×),
                // not a fixed 500 ms; AH buys still cut it short. After a
                // listing the configured delay is a hard floor (it guards against
                // "Sending packets too fast"), so the jitter only adds on top.
                if !interrupted {
                    let delay = if matches!(
                        cmd.command_type,
                        frikadellen_baf::types::CommandType::SellToAuction { .. }
                    ) {
                        frikadellen_baf::stealth::rest_at_least_ms(std::cmp::max(
                            command_delay_ms,
                            auction_listing_delay_ms,
                        ))
                    } else {
                        frikadellen_baf::stealth::command_rest_ms(command_delay_ms)
                    };
                    if rest_unless_critical(&command_queue_processor, delay).await {
                        debug!(
                            "[Queue] Critical command waiting — cut {}ms rest short",
                            delay
                        );
                    }
                }
            } else {
                // Queue is empty — wait for a notification instead of busy-polling.
                // Times out after 500 ms so paused-state and other periodic checks
                // still run promptly even when no commands arrive.
                let _ = tokio::time::timeout(Duration::from_millis(500), &mut notified).await;
            }
        }
    });
    // Without the queue processor the bot stays online but does nothing. It
    // may have died in the middle of a GUI flow, so start over cleanly.
    tokio::spawn(async move {
        if let Err(e) = queue_task.await {
            error!("[Queue] Command processor died: {}", e);
            frikadellen_baf::utils::exit_after_panic(session_start.elapsed()).await;
        }
    });

    // Bot will complete its startup sequence automatically
    // The state will transition from Startup -> Idle after initialization
    info!("BAF initialization started - waiting for bot to complete setup...");

    // Set up console input handler for commands
    info!("Console interface ready - type commands and press Enter:");
    info!("  /cofl <command> - Send command to COFL websocket");
    info!("  /<command> - Send command to Minecraft");
    info!("  /trex sellinv - Force-list the whole inventory at finder prices");
    info!("  /trex logout [all] - Clear cached Microsoft login (restart to switch account)");
    info!("  <text> - Send chat message to COFL websocket");

    // `/trex sellinv` → wake the finder auto-lister for an immediate FORCED
    // inventory upload (finder ignores its confidence filter, still refuses
    // items without enough sold samples and reports those back).
    let force_list_notify = std::sync::Arc::new(tokio::sync::Notify::new());

    // Spawn console input handler (only when enabled in config).  When disabled,
    // stdin is left untouched — useful when running headless / as a service.
    let ws_client_for_console = ws_client.clone();
    let command_queue_for_console = command_queue.clone();
    let bot_client_for_console = bot_client.clone();
    let force_list_notify_console = force_list_notify.clone();
    let ingame_names_for_console = ingame_names.clone();
    let console_input_enabled = config.enable_console_input;

    tokio::spawn(async move {
        if !console_input_enabled {
            info!("[Console] Console input disabled (enable_console_input = false)");
            return;
        }
        // Rustyline provides readline with history (up/down arrow key navigation) and
        // proper terminal handling. Since it's a blocking API we drive it in a
        // dedicated blocking task and send each line over an mpsc channel.
        let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        tokio::task::spawn_blocking(move || {
            let mut rl = match rustyline::DefaultEditor::new() {
                Ok(ed) => ed,
                Err(e) => {
                    eprintln!("[Console] Failed to initialize readline: {}", e);
                    return;
                }
            };
            loop {
                match rl.readline("") {
                    Ok(line) => {
                        let _ = rl.add_history_entry(line.as_str());
                        if line_tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(rustyline::error::ReadlineError::Interrupted) => {
                        // Ctrl-C in readline: forward as a shutdown signal
                        let _ = line_tx.send("__SHUTDOWN__".to_string());
                        break;
                    }
                    Err(rustyline::error::ReadlineError::Eof) => {
                        // Ctrl-D / end of stdin
                        break;
                    }
                    Err(e) => {
                        eprintln!("[Console] Readline error: {}", e);
                        break;
                    }
                }
            }
        });

        while let Some(line) = line_rx.recv().await {
            let input = line.trim();
            if input == "__SHUTDOWN__" {
                info!("Received Ctrl+C — shutting down BAF...");
                frikadellen_baf::logging::exit_process(0);
            }
            if input.is_empty() {
                continue;
            }

            let lowercase_input = input.to_lowercase();

            // `/hypixel ping` (alias `/ping`): report the TRUE game-connection RTT.
            //
            // The live figure comes from the vanilla F3+3 play-ping
            // (ServerboundPingRequest/ClientboundPongResponse) that the bot sends
            // on its actual game socket every few seconds — so it travels the
            // exact path gameplay does, INCLUDING any SOCKS proxy hop. The SLP
            // probe (measure()) opens a separate status connection straight to
            // mc.hypixel.net, which Cloudflare answers at its nearest edge and
            // which skips the proxy entirely — that's why it reads absurdly low
            // (e.g. 3ms) and must not be treated as the real latency.
            if lowercase_input == "/hypixel ping" || lowercase_input == "/ping" {
                info!("[Ping] Reporting live game-connection RTT (F3+3) + SLP edge probe …");
                tokio::spawn(async move {
                    // Live in-connection RTT — the number that actually matters.
                    match frikadellen_baf::hypixel_ping::latest_live_ping_ms() {
                        Some(live) => print_mc_chat(&format!(
                            "§f[§4BAF§f]: §bPing §7→ §agame connection {}ms §7(live, via proxy path)",
                            live
                        )),
                        None => print_mc_chat(
                            "§f[§4BAF§f]: §eLive game ping not measured §7(it runs only while adaptive bed timing is on, from ~15s after login) — showing edge probe only",
                        ),
                    }
                    // SLP edge probe for comparison — explicitly labelled so it is
                    // never mistaken for the real latency.
                    match frikadellen_baf::hypixel_ping::measure(4, std::time::Duration::from_millis(200)).await {
                        Ok(s) => print_mc_chat(&format!(
                            "§f[§4BAF§f]: §7edge/SLP probe → avg {}ms (min {}ms, max {}ms) — skips proxy, hits Cloudflare edge",
                            s.avg.as_millis(), s.min.as_millis(), s.max.as_millis()
                        )),
                        Err(e) => print_mc_chat(&format!("§f[§4BAF§f]: §7edge/SLP probe failed: {}", e)),
                    }
                });
                continue;
            }

            // `/trex sellinv` — force-list the whole inventory at finder prices.
            //
            // The finder is reached one of two ways depending on the deployment:
            //   • COFL-primary (websocket_url = coflnet): the dedicated finder
            //     lister socket (role=lister) does the forced upload — poke it
            //     via force_list_notify. Sending inventory over the primary
            //     socket here would just spam COFL, which can't price it, so
            //     send_inventory() is a no-op in that mode.
            //   • finder-only (websocket_url = finder): send_inventory() uploads
            //     directly over the primary socket.
            // We do both; each is inert in the mode it doesn't apply to.
            if lowercase_input == "/trex sellinv" || lowercase_input == "trex sellinv" {
                print_mc_chat("§f[§4BAF§f]: §bForce-selling inventory via finder...");
                force_list_notify_console.notify_one();
                if let Some(inv) = bot_client_for_console.get_cached_inventory_json() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&inv) {
                        let items = v.get("slots").cloned().unwrap_or(serde_json::json!([]));
                        if let Err(e) = ws_client_for_console.send_inventory(&items, true).await {
                            print_mc_chat(&format!(
                                "§f[§4BAF§f]: §cFailed to upload inventory: {}",
                                e
                            ));
                        }
                    }
                } else {
                    print_mc_chat("§f[§4BAF§f]: §cNo cached inventory yet");
                }
                continue;
            }

            // `/trex logout [all]` — clear azalea's cached Microsoft login so the
            // next start prompts a fresh sign-in. Without this, tokens cached in
            // ~/.minecraft/azalea-auth.json survive log-deletion and redownload,
            // so the bot keeps reusing the previous account and never offers a
            // sign-in for a different one. `/trex logout all` wipes every cached
            // account; plain `/trex logout` clears only this bot's configured IGNs.
            if lowercase_input == "/trex logout"
                || lowercase_input == "trex logout"
                || lowercase_input == "/trex logout all"
                || lowercase_input == "trex logout all"
            {
                let wipe_all = lowercase_input.ends_with("all");
                let keys: Vec<String> = if wipe_all {
                    Vec::new()
                } else {
                    ingame_names_for_console.clone()
                };
                match clear_azalea_auth_cache(&keys) {
                    Ok(0) => print_mc_chat("§f[§4BAF§f]: §eNo cached login found to clear (already logged out)."),
                    Ok(n) => print_mc_chat(&format!(
                        "§f[§4BAF§f]: §aCleared {} cached login{}. §7Restart the bot to sign in with a different account.",
                        n, if n == 1 { "" } else { "s" }
                    )),
                    Err(e) => print_mc_chat(&format!("§f[§4BAF§f]: §cFailed to clear cached login: {}", e)),
                }
                continue;
            }

            // Handle /cofl and /baf commands (matching TypeScript consoleHandler.ts)
            if lowercase_input.starts_with("/cofl") || lowercase_input.starts_with("/baf") {
                let parts: Vec<&str> = input.split_whitespace().collect();
                if parts.len() > 1 {
                    let command = parts[1];
                    let args = parts[2..].join(" ");

                    // Handle locally-processed commands (matching TypeScript consoleHandler.ts)
                    match command.to_lowercase().as_str() {
                        "queue" => {
                            // Show command queue status
                            let depth = command_queue_for_console.len();
                            info!("━━━━━━━ Command Queue Status ━━━━━━━");
                            info!("Queue depth: {}", depth);
                            info!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
                            continue;
                        }
                        "clearqueue" => {
                            // Clear command queue
                            command_queue_for_console.clear();
                            info!("Command queue cleared");
                            continue;
                        }
                        // `/cofl ping` is handled server-side by Coflnet (a ping-pong
                        // round-trip measured over the modsocket); we forward it like
                        // any other command rather than intercepting it.
                        // TODO: Add other local commands like forceClaim, connect, sellbz when implemented
                        _ => {
                            // Fall through to send to websocket
                        }
                    }

                    // Send to websocket with command as type
                    // Match TypeScript: data field must be JSON-stringified (double-encoded)
                    let data_json = match serde_json::to_string(&args) {
                        Ok(json) => json,
                        Err(e) => {
                            error!("Failed to serialize command args: {}", e);
                            "\"\"".to_string()
                        }
                    };
                    let message = serde_json::json!({
                        "type": command,
                        "data": data_json  // JSON-stringified to match TypeScript JSON.stringify()
                    })
                    .to_string();

                    if let Err(e) = ws_client_for_console.send_message(&message).await {
                        error!("Failed to send command to websocket: {}", e);
                    } else {
                        info!("Sent command to COFL: {} {}", command, args);
                    }
                } else {
                    // Bare /cofl or /baf command - send as chat type with empty data
                    let data_json = serde_json::to_string("").unwrap();
                    let message = serde_json::json!({
                        "type": "chat",
                        "data": data_json
                    })
                    .to_string();

                    if let Err(e) = ws_client_for_console.send_message(&message).await {
                        error!("Failed to send bare /cofl command to websocket: {}", e);
                    }
                }
            }
            // Handle other slash commands - send to Minecraft
            else if input.starts_with('/') {
                command_queue_for_console.enqueue(
                    frikadellen_baf::types::CommandType::SendChat {
                        message: input.to_string(),
                    },
                    frikadellen_baf::types::CommandPriority::High,
                    false,
                );
                info!("Queued Minecraft command: {}", input);
            }
            // Non-slash messages go to websocket as chat (matching TypeScript)
            else {
                // Match TypeScript: data field must be JSON-stringified
                let data_json = match serde_json::to_string(&input) {
                    Ok(json) => json,
                    Err(e) => {
                        error!("Failed to serialize chat message: {}", e);
                        "\"\"".to_string()
                    }
                };
                let message = serde_json::json!({
                    "type": "chat",
                    "data": data_json  // JSON-stringified to match TypeScript JSON.stringify()
                })
                .to_string();

                if let Err(e) = ws_client_for_console.send_message(&message).await {
                    error!("Failed to send chat to websocket: {}", e);
                } else {
                    debug!("Sent chat to COFL: {}", input);
                }
            }
        }
    });

    // COFL now automatically sends bazaar flip recommendations — no periodic
    // request needed (previously sent getbazaarflips every 5 minutes).

    // Periodic scoreboard upload every 5 seconds (matching TypeScript setInterval purse update)
    {
        let ws_client_scoreboard = ws_client.clone();
        let bot_client_scoreboard = bot_client.clone();
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(5)).await;
                if bot_client_scoreboard.state().allows_commands() {
                    let scoreboard_lines = bot_client_scoreboard.get_scoreboard_lines();
                    if !scoreboard_lines.is_empty() {
                        let data_json = serde_json::to_string(&scoreboard_lines)
                            .unwrap_or_else(|_| "[]".to_string());
                        let msg =
                            serde_json::json!({"type": "uploadScoreboard", "data": data_json})
                                .to_string();
                        if let Err(e) = ws_client_scoreboard.send_message(&msg).await {
                            debug!("Failed to send periodic scoreboard upload: {}", e);
                        } else {
                            debug!("[Scoreboard] Uploaded to COFL: {:?}", scoreboard_lines);
                        }
                    }
                }
            }
        });
    }

    // Periodic inventory upload to finder (every 60s)
    {
        let bc = bot_client.clone();
        let ws = ws_client.clone();
        tokio::spawn(async move {
            // ~60 s ×0.7-1.5: the upload makes Coflnet send recommendations,
            // so a fixed period would put bazaar work on a clock too.
            loop {
                sleep(Duration::from_secs(
                    frikadellen_baf::stealth::jittered_secs(60),
                ))
                .await;
                if bc.is_auction_at_limit() {
                    continue;
                }
                if let Some(inv) = bc.get_cached_inventory_json() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&inv) {
                        let items = v.get("slots").cloned().unwrap_or(serde_json::json!([]));
                        let _ = ws.send_inventory(&items, false).await;
                    }
                }
            }
        });
    }

    // Periodic bazaar order check — collect filled orders and cancel stale ones.
    // Driven by config.bazaar_order_check_interval_seconds (default 30s).
    //
    // Always spawned, then gated on the LIVE `enable_bazaar_flips` atomic each
    // tick: the web panel can toggle bazaar flips at runtime, and a boot-time
    // snapshot of the config would leave this timer claiming the user's orders
    // for the rest of the session after they switched the finder off.
    {
        let bot_client_orders = bot_client.clone();
        let command_queue_orders = command_queue.clone();
        let bazaar_flips_paused_orders = bazaar_flips_paused.clone();
        let bazaar_tracker_orders = bazaar_tracker.clone();
        let enable_bazaar_flips_orders = enable_bazaar_flips.clone();
        let order_interval = config.bazaar_order_check_interval_seconds;
        let cancel_minutes_per_million = config.bazaar_order_cancel_minutes_per_million;
        tokio::spawn(async move {
            use frikadellen_baf::types::{CommandPriority, CommandType};
            // Give startup workflow time to complete before starting periodic checks
            sleep(Duration::from_secs(120)).await;
            loop {
                // ×0.7-1.5 each round: a fixed period shows up as a spike in
                // the packet autocorrelation.
                sleep(Duration::from_secs(
                    frikadellen_baf::stealth::jittered_secs(order_interval),
                ))
                .await;
                // Right after the bazaar resumed from an AH countdown: wait a
                // further 5-40 s, so visits are not phase-locked to the minute.
                if frikadellen_baf::stealth::ms_since_bazaar_resume() < 40_000 {
                    sleep(Duration::from_secs(
                        frikadellen_baf::stealth::draw_order_visit_delay_secs(),
                    ))
                    .await;
                }
                // Bazaar flips off (config or live web-panel toggle) → do not
                // manage orders at all: no cancelling, no claiming.  The user's
                // own / co-op orders are theirs to collect.
                if !enable_bazaar_flips_orders.load(Ordering::Relaxed) {
                    debug!("[BazaarOrders] Skipping periodic order check — bazaar flips disabled");
                    continue;
                }
                // Skip during AH pause — ManageOrders would be deferred anyway
                // and will be re-queued when bazaar flips resume.
                if bazaar_flips_paused_orders.load(Ordering::Relaxed) {
                    debug!("[BazaarOrders] Skipping periodic order check — AH flips incoming");
                    continue;
                }
                // Skip when the tracker has no filled orders AND age-based
                // cancellation is disabled.  When cancel_minutes_per_million > 0
                // the periodic run is the only mechanism that cancels stale
                // unfilled orders, so we must not skip it even when nothing
                // appears filled — the ManageOrders handler will close
                // immediately if it finds nothing actionable.
                if !bazaar_tracker_orders.has_filled_orders() && cancel_minutes_per_million == 0 {
                    debug!("[BazaarOrders] No filled orders in tracker — skipping periodic ManageOrders");
                    continue;
                }
                if !bazaar_tracker_orders.order_visit_due() {
                    debug!("[BazaarOrders] Orders checked recently and nothing filled — skipping periodic ManageOrders");
                    continue;
                }
                // When inventory is full, ManageOrders can't collect buy orders
                // and repeatedly opening/closing the bazaar GUI generates packet
                // spam that risks a kick.  Wait 90 s to give the player (or
                // InstaSell) time to free space, then clear the flag so
                // ManageOrders can retry BUY collection once.  If the inventory
                // is still full, the flag will be re-set on the next failed
                // claim attempt.
                if bot_client_orders.is_inventory_full() {
                    debug!(
                        "[BazaarOrders] Inventory full — waiting extra 90s before next order check"
                    );
                    sleep(Duration::from_secs(90)).await;
                    bot_client_orders.clear_inventory_full();
                    debug!(
                        "[BazaarOrders] Inventory full cooldown elapsed — clearing flag for retry"
                    );
                }
                if bot_client_orders.state().allows_commands()
                    && !command_queue_orders.has_manage_orders()
                {
                    debug!(
                        "[BazaarOrders] Periodic order check triggered (every {}s)",
                        order_interval
                    );
                    command_queue_orders.enqueue(
                        CommandType::ManageOrders {
                            cancel_open: false,
                            target_item: None,
                        },
                        CommandPriority::Normal,
                        false,
                    );
                }
            }
        });
    }

    // Periodic stale bazaar order cleanup, only a backstop: every read of the
    // orders window already drops what is gone. Sell offers stay open for
    // hours, and the old 30 min limit forgot 247 live orders in 8.5 h, so buys
    // took the slots kept free for sell offers.
    {
        let bazaar_tracker_cleanup = bazaar_tracker.clone();
        tokio::spawn(async move {
            let max_age_secs: u64 = 7 * 24 * 3600;
            loop {
                sleep(Duration::from_secs(60)).await;
                let removed = bazaar_tracker_cleanup.remove_stale_orders(max_age_secs);
                if removed > 0 {
                    info!(
                        "[BazaarTracker] Cleaned up {} stale order(s) older than {}m",
                        removed,
                        max_age_secs / 60
                    );
                }
            }
        });
    }

    // --- Periodic chatBatch upload to Coflnet ---
    // Sends accumulated Hypixel chat messages as a JSON array so Coflnet's
    // ChatBatchCommand can process purchases, collections, and other events.
    {
        let bot_client_chat_batch = bot_client.clone();
        let ws_client_chat_batch = ws_client.clone();
        tokio::spawn(async move {
            // Wait a bit for the bot to connect before starting uploads.
            sleep(Duration::from_secs(30)).await;
            loop {
                sleep(Duration::from_secs(2)).await;
                let batch = bot_client_chat_batch.drain_chat_batch();
                if batch.is_empty() {
                    continue;
                }
                let data_json = serde_json::to_string(&batch).unwrap_or_else(|_| "[]".to_string());
                let msg = serde_json::json!({
                    "type": "chatBatch",
                    "data": data_json
                })
                .to_string();
                if let Err(e) = ws_client_chat_batch.send_message(&msg).await {
                    debug!("[ChatBatch] Failed to send chatBatch to Coflnet: {}", e);
                } else {
                    debug!("[ChatBatch] Sent {} message(s) to Coflnet", batch.len());
                }
            }
        });
    }

    // Keep the API-side view of this account's own auctions warm, so the claim
    // sweep can tell our sold auctions from a co-op member's without ever
    // blocking on HTTP with a GUI window open. Spawned unconditionally and idle
    // while the option is off, so toggling it from the web panel takes effect
    // immediately instead of at the next restart.
    {
        let bot_client_own = bot_client.clone();
        let api_key_own = config.hypixel_api_key.clone();
        tokio::spawn(async move {
            loop {
                if frikadellen_baf::auction_ownership::enabled() {
                    let name = bot_client_own.ingame_name.read().clone();
                    if !name.is_empty() {
                        frikadellen_baf::auction_ownership::refresh_remote(
                            &name,
                            api_key_own.as_deref(),
                        )
                        .await;
                    }
                }
                sleep(Duration::from_secs(
                    frikadellen_baf::auction_ownership::REFRESH_INTERVAL_SECS,
                ))
                .await;
            }
        });
    }

    // Claims follow signals (src/ah_claims.rs): a sale that was announced but
    // not collected, a listing past its end time, and a blind sweep about
    // every 45 min (it was every 5 min and nearly always found nothing).
    // Announced sales and Coflnet's CollectAuctions queue their claim directly.
    if config.enable_ah_flips {
        let bot_client_ah_claim = bot_client.clone();
        let command_queue_ah_claim = command_queue.clone();
        tokio::spawn(async move {
            use frikadellen_baf::types::{CommandPriority, CommandType};
            // Give startup workflow time to complete before periodic checks.
            sleep(Duration::from_secs(120)).await;
            let mut sweep_secs = frikadellen_baf::stealth::jittered_secs(
                frikadellen_baf::ah_claims::SWEEP_INTERVAL_SECS,
            );
            loop {
                sleep(Duration::from_secs(
                    frikadellen_baf::stealth::jittered_secs(PERIODIC_AH_CLAIM_CHECK_INTERVAL_SECS),
                ))
                .await;
                let snapshot = bot_client_ah_claim.get_cached_my_auctions_json();
                let Some(reason) =
                    frikadellen_baf::ah_claims::claim_due(snapshot.as_deref(), sweep_secs)
                else {
                    continue;
                };
                let bot_state = bot_client_ah_claim.state();
                let queue_empty = command_queue_ah_claim.is_empty();
                if should_enqueue_periodic_auction_claim(bot_state, queue_empty)
                    && !command_queue_ah_claim.has_claim_sold()
                {
                    info!("[ClaimSold] Claiming: {}", reason.describe());
                    command_queue_ah_claim.enqueue(
                        CommandType::ClaimSoldItem,
                        CommandPriority::Normal,
                        false,
                    );
                    if reason == frikadellen_baf::ah_claims::ClaimReason::Sweep {
                        sweep_secs = frikadellen_baf::stealth::jittered_secs(
                            frikadellen_baf::ah_claims::SWEEP_INTERVAL_SECS,
                        );
                    }
                }
            }
        });
    }

    // Slot swap (src/ah_slot_swap.rs): with the AH full, cancel the worst
    // listing so a waiting fresh flip worth ah_slot_swap_flip_profit can go
    // up. Only when the bot is idle with nothing queued (AH buys first),
    // outside the AH flip window, at most once per AH_SLOT_SWAP_COOLDOWN_SECS.
    if config.enable_ah_flips && config.ah_slot_swap_flip_profit > 0 {
        let bot = bot_client.clone();
        let queue = command_queue.clone();
        let tracker = flip_tracker.clone();
        let ah_window = bazaar_flips_paused.clone();
        let min_profit = config.ah_slot_swap_flip_profit;
        let chat = chat_tx.clone();
        tokio::spawn(async move {
            use frikadellen_baf::ah_slot_swap as swap;
            use frikadellen_baf::types::{CommandPriority, CommandType};
            sleep(Duration::from_secs(180)).await;
            loop {
                sleep(Duration::from_secs(
                    frikadellen_baf::stealth::jittered_secs(60),
                ))
                .await;
                if !bot.is_auction_at_limit()
                    || bot.is_startup_in_progress()
                    || !bot.state().allows_commands()
                    || ah_window.load(Ordering::Relaxed)
                    || !queue.is_empty()
                    || !swap::swap_allowed(AH_SLOT_SWAP_COOLDOWN_SECS)
                {
                    continue;
                }
                let (Some(inv), Some(snapshot)) = (
                    bot.get_cached_inventory_json(),
                    bot.get_cached_my_auctions_json(),
                ) else {
                    continue;
                };
                // A sold or expired auction still holds a slot: claiming it
                // frees one without a cancel (the claim task does that).
                if serde_json::from_str::<Vec<serde_json::Value>>(&snapshot)
                    .unwrap_or_default()
                    .iter()
                    .any(|a| a.get("status").and_then(|s| s.as_str()) != Some("active"))
                {
                    continue;
                }
                let now_ms = chrono::Utc::now().timestamp_millis();
                let now_s = (now_ms / 1000).max(0) as u64;
                // The most profitable fresh flip waiting in the inventory.
                let mut best: Option<(swap::WaitingListing, u64, i64)> = None;
                for w in swap::waiting() {
                    let Some(slot) = inventory_slot_of(&inv, &w.item_name) else {
                        swap::forget_waiting(&w.item_name);
                        continue;
                    };
                    let Some((_, held, profit)) = tracked_buy_facts(&tracker, &w.item_name) else {
                        continue;
                    };
                    let (listed, _) = frikadellen_baf::auction_ownership::listing_stats(
                        &w.item_name,
                        0,
                        now_s.saturating_sub(held),
                    );
                    if listed > 0
                        || swap::was_swapped_out(&w.item_name)
                        || profit < min_profit as i64
                    {
                        continue;
                    }
                    if best.as_ref().is_none_or(|b| profit > b.2) {
                        best = Some((w, slot, profit));
                    }
                }
                let Some((flip, slot, profit)) = best else {
                    continue;
                };
                let listings = swap::active_listings(&snapshot);
                let facts = |l: &swap::ActiveListing| {
                    let tracked = tracked_buy_facts(&tracker, &l.item_name);
                    let since = tracked
                        .map(|(_, held, _)| now_s.saturating_sub(held))
                        .unwrap_or_else(|| now_s.saturating_sub(7 * 86_400));
                    let (count, at) = frikadellen_baf::auction_ownership::listing_stats(
                        &l.item_name,
                        l.starting_bid as i64,
                        since,
                    );
                    swap::ListingFacts {
                        buy_price: tracked.map(|t| t.0),
                        held_secs: tracked.map(|t| t.1),
                        // Without the buy time, a count over 7 days would
                        // mix several units of the same item.
                        listings_since_buy: if tracked.is_some() { count } else { 0 },
                        listed_secs: at.map(|a| now_s.saturating_sub(a)),
                    }
                };
                let Some(victim) = swap::pick_victim(&listings, facts, &flip.item_name, now_ms)
                else {
                    continue;
                };
                if !swap::worth_swapping(profit, min_profit, victim.listing.starting_bid) {
                    continue;
                }
                info!(
                    "[SlotSwap] AH full: cancelling \"{}\" @ {} ({}) to list fresh flip \"{}\" @ {} (est. profit {})",
                    victim.listing.item_name,
                    victim.listing.starting_bid,
                    victim.reason,
                    flip.item_name,
                    flip.starting_bid,
                    profit
                );
                let baf_msg = format!(
                    "§f[§4BAF§f]: §e🔁 AH full — swapping out §r{}§r §7({}) for fresh flip §r{}§r §7(+{})",
                    victim.listing.item_name,
                    victim.reason,
                    flip.item_name,
                    format_coins(profit)
                );
                print_mc_chat(&baf_msg);
                let _ = chat.send(baf_msg);
                swap::note_swap(&victim.listing.item_name, victim.listing.starting_bid);
                swap::forget_waiting(&flip.item_name);
                queue.enqueue(
                    CommandType::CancelAuction {
                        item_name: victim.listing.item_name.clone(),
                        starting_bid: victim.listing.starting_bid as i64,
                    },
                    CommandPriority::High,
                    false,
                );
                queue.enqueue(
                    CommandType::SellToAuction {
                        item_name: flip.item_name,
                        starting_bid: flip.starting_bid,
                        duration_hours: flip.duration_hours,
                        item_slot: Some(slot),
                        item_id: flip.item_id,
                        priced_count: 1,
                    },
                    CommandPriority::High,
                    false,
                );
            }
        });
    }

    // Idle-inventory failsafe: if no AH auction has been listed for 30 minutes,
    // force-claim sold/purchased auctions and request `/cofl sellinventory` to
    // unblock any stuck inventory.
    if config.enable_ah_flips {
        let bot_client_idle = bot_client.clone();
        let command_queue_idle = command_queue.clone();
        let ws_client_idle = ws_client.clone();
        let last_listed_idle = last_auction_listed_at.clone();
        tokio::spawn(async move {
            use frikadellen_baf::types::{CommandPriority, CommandType};
            // Wait for startup to complete before starting idle checks.
            sleep(Duration::from_secs(INVENTORY_IDLE_SELLINVENTORY_SECS)).await;
            // The idle threshold is redrawn (30 min ×0.7-1.5) after each firing,
            // so the failsafe does not fire on a fixed half-hour clock.
            let mut threshold =
                frikadellen_baf::stealth::jittered_secs(INVENTORY_IDLE_SELLINVENTORY_SECS);
            loop {
                // Sleep for the remaining time until the threshold, capped to 60s minimum.
                let elapsed = last_listed_idle.lock().unwrap().elapsed().as_secs();
                let remaining = threshold.saturating_sub(elapsed);
                sleep(Duration::from_secs(remaining.max(60))).await;

                let elapsed = last_listed_idle.lock().unwrap().elapsed().as_secs();
                if elapsed < threshold {
                    continue;
                }
                threshold =
                    frikadellen_baf::stealth::jittered_secs(INVENTORY_IDLE_SELLINVENTORY_SECS);
                let bot_state = bot_client_idle.state();
                if !bot_state.allows_commands() {
                    continue;
                }
                info!(
                    "[IdleInventory] No auction listed for {}m — forcing claim + sellinventory",
                    elapsed / 60
                );

                // Clear stale blocking flags that may have been set earlier in
                // the session.  AH slots can free up from expired auctions
                // (which don't trigger ItemSold), so the bot must retry.
                // Bazaar order-limit flags can also become stale if the
                // "coins from selling/buying" chat message was missed.
                if bot_client_idle.is_auction_at_limit() {
                    info!("[IdleInventory] Clearing stale auction_at_limit flag");
                    bot_client_idle.clear_auction_at_limit();
                }
                if bot_client_idle.is_auction_slot_blocked() {
                    info!("[IdleInventory] Clearing stale auction_slot_blocked flag");
                    bot_client_idle.clear_auction_slot_blocked();
                }
                if bot_client_idle.is_bazaar_at_limit() {
                    info!("[IdleInventory] Clearing stale bazaar_at_limit flag");
                    bot_client_idle.clear_bazaar_at_limit();
                }

                // Force-claim sold auctions, unless a claim ran in the last
                // 30 min (sales and expiries trigger their own claims now).
                if frikadellen_baf::ah_claims::minutes_since_last_claim().is_none_or(|m| m >= 30) {
                    command_queue_idle.enqueue(
                        CommandType::ClaimSoldItem,
                        CommandPriority::Normal,
                        false,
                    );
                }
                // Force-claim purchased items (won bids)
                if !bot_client_idle.is_inventory_near_full() {
                    command_queue_idle.enqueue(
                        CommandType::ClaimPurchasedItem,
                        CommandPriority::Normal,
                        false,
                    );
                }
                // Upload inventory and request `/cofl sellinventory`
                let ws = ws_client_idle.clone();
                let bot_inv = bot_client_idle.clone();
                tokio::spawn(async move {
                    // Small delay to let the claim commands start first.
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                    if let Some(inv_json) = bot_inv.get_cached_inventory_json() {
                        let upload_msg = serde_json::json!({
                            "type": "uploadInventory",
                            "data": inv_json
                        })
                        .to_string();
                        let _ = ws.send_message(&upload_msg).await;
                        // Let COFL ingest the uploaded inventory before selling.
                        tokio::time::sleep(tokio::time::Duration::from_millis(600)).await;
                    }
                    let msg = serde_json::json!({
                        "type": "sellinventory",
                        "data": serde_json::to_string("").unwrap_or_default()
                    })
                    .to_string();
                    if let Err(e) = ws.send_message(&msg).await {
                        tracing::warn!("[IdleInventory] Failed to send sellinventory: {}", e);
                    } else {
                        tracing::info!(
                            "[IdleInventory] Forced sellinventory after {}m idle",
                            elapsed / 60
                        );
                    }
                });
                // Reset the timer so we don't spam every minute.
                *last_listed_idle.lock().unwrap() = Instant::now();
            }
        });
    }

    // Periodic log cleanup — delete archived logs older than 7 days once a day.
    frikadellen_baf::logging::spawn_periodic_log_cleanup();

    // Keep a fresh Hypixel ping figure so bed timing can lead clicks by the real
    // connection latency (refreshed every 60s; also updated by `/hypixel ping`).
    frikadellen_baf::hypixel_ping::spawn_background_refresher(std::time::Duration::from_secs(60));

    // Island guard: when the sidebar does not show the island, get home with the
    // fewest commands that can work from where the bot actually is.
    //  - Inside SkyBlock (sidebar shows a ⏣ area): one /is. No server hop.
    //  - Outside SkyBlock (lobby, limbo), or a /is from "SkyBlock" that did not
    //    land because the sidebar was stale: /lobby → /play sb, then /is only if
    //    the sidebar shows SkyBlock afterwards. A /is typed in a lobby is an
    //    "Unknown command" no player sends every few minutes.
    //  - /play sb that never reaches SkyBlock (the config-phase stall seen after
    //    Hypixel evacuations) is retried once, then the process restarts: a fresh
    //    login is routed straight to SkyBlock, retries on the stuck link are not.
    //  - Maintenance: the chat handler takes the bot offline, nothing here runs.
    {
        let bot_client_island = bot_client.clone();
        let command_queue_island = command_queue.clone();
        let chat_tx_island = chat_tx.clone();
        tokio::spawn(async move {
            use frikadellen_baf::types::{BotState, CommandPriority, CommandType};

            // Give the startup workflow time to complete before we start checking.
            sleep(Duration::from_secs(60)).await;

            // Consecutive guard rounds that did not end at home (drives backoff).
            let mut consecutive_rejoin_attempts: u32 = 0;
            // A /is sent from inside SkyBlock that did not land on the island.
            let mut island_miss = false;
            // Consecutive /play sb attempts that never reached SkyBlock.
            let mut transfer_stalls: u32 = 0;

            loop {
                sleep(Duration::from_secs(10)).await;

                // A manual (web GUI) or rest-break disconnect wants the bot to
                // stay OFFLINE. state() is Idle in that case, which would
                // otherwise make us treat the bot as "free" and spam rejoin
                // commands / "returning to island" chat every 10s. Respect the
                // deliberate disconnect and do nothing until a restart clears it.
                if bot_client_island.is_disconnect_requested() {
                    consecutive_rejoin_attempts = 0;
                    continue;
                }

                // SkyBlock is closed: the maintenance executor is taking the bot
                // offline. Nothing to send.
                if skyblock_in_maintenance() {
                    consecutive_rejoin_attempts = 0;
                    transfer_stalls = 0;
                    continue;
                }

                // Don't interfere while the bot is actively doing work.
                // Any non-Idle state means the bot is in a GUI workflow (bazaar,
                // purchasing, selling, claiming, …) and may have navigated away
                // from the island — that is NOT a reason to rejoin.
                if bot_client_island.state() != BotState::Idle {
                    consecutive_rejoin_attempts = 0;
                    continue;
                }

                let lines = bot_client_island.get_scoreboard_lines();

                // Scoreboard not yet populated — skip until it has data.
                if lines.is_empty() {
                    continue;
                }

                // Limbo keeps the last sidebar, so there it proves nothing.
                if sidebar_shows_home(&lines) && !bot_client_island.in_limbo() {
                    consecutive_rejoin_attempts = 0;
                    island_miss = false;
                    transfer_stalls = 0;
                    continue;
                }

                consecutive_rejoin_attempts += 1;

                // Safety cap: after REJOIN_MAX_ATTEMPTS consecutive failures,
                // reset the counter so the backoff does not grow unbounded.
                if consecutive_rejoin_attempts >= REJOIN_MAX_ATTEMPTS {
                    warn!(
                        "[AFKHandler] {} consecutive rejoin attempts failed — resetting backoff",
                        REJOIN_MAX_ATTEMPTS
                    );
                    consecutive_rejoin_attempts = 1;
                }

                // Exponential backoff: after repeated failures, wait longer to avoid
                // infinite transfer cooldown when kicked from SkyBlock.
                if consecutive_rejoin_attempts > 1 {
                    let backoff_secs = std::cmp::min(
                        REJOIN_BACKOFF_BASE_SECS * consecutive_rejoin_attempts as u64,
                        REJOIN_MAX_BACKOFF_SECS,
                    );
                    let baf_msg = format!(
                        "§f[§4BAF§f]: §cRejoin attempt #{} — waiting {}s before retry...",
                        consecutive_rejoin_attempts, backoff_secs
                    );
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_island.send(baf_msg);
                    warn!(
                        "[AFKHandler] Consecutive rejoin attempt #{} — backing off {}s",
                        consecutive_rejoin_attempts, backoff_secs
                    );
                    sleep(Duration::from_secs(backoff_secs)).await;
                    // The world may have moved on during the backoff.
                    if skyblock_in_maintenance()
                        || bot_client_island.state() != BotState::Idle
                        || (sidebar_shows_home(&bot_client_island.get_scoreboard_lines())
                            && !bot_client_island.in_limbo())
                    {
                        continue;
                    }
                }

                let lines = bot_client_island.get_scoreboard_lines();
                match island_guard_route(
                    current_skyblock_area(&lines).as_deref(),
                    island_miss || bot_client_island.in_limbo(),
                ) {
                    IslandRoute::IslandCommand(area) => {
                        // Name the area (e.g. Hypixel evacuated us to the Hub on
                        // a server restart) so an irregular world change shows.
                        let baf_msg = format!(
                            "§f[§4BAF§f]: §eIrregular world change — now in §f{}§e, returning to island...",
                            area
                        );
                        print_mc_chat(&baf_msg);
                        let _ = chat_tx_island.send(baf_msg);
                        info!(
                            "[AFKHandler] In SkyBlock ({}) but off island — sending /is",
                            area
                        );
                        command_queue_island.enqueue(
                            CommandType::GoToIsland,
                            CommandPriority::High,
                            false,
                        );
                        sleep(Duration::from_secs(15)).await;
                        island_miss =
                            !sidebar_shows_home(&bot_client_island.get_scoreboard_lines())
                                && bot_client_island.state() == BotState::Idle;
                    }
                    IslandRoute::PlaySkyblock => {
                        island_miss = false;
                        if transfer_stalls >= TRANSFER_STALL_RESTART_AFTER {
                            let baf_msg = format!(
                                "§f[§4BAF§f]: §c/play sb stalled {} times — restarting for a fresh login",
                                transfer_stalls
                            );
                            print_mc_chat(&baf_msg);
                            let _ = chat_tx_island.send(baf_msg);
                            error!(
                                "[AFKHandler] /play sb never reached SkyBlock {} times — restarting process",
                                transfer_stalls
                            );
                            sleep(Duration::from_secs(2)).await;
                            restart_process();
                        }
                        let baf_msg =
                            "§f[§4BAF§f]: §eNot in SkyBlock — rejoining SkyBlock...".to_string();
                        print_mc_chat(&baf_msg);
                        let _ = chat_tx_island.send(baf_msg);
                        info!("[AFKHandler] Not in SkyBlock — sending /lobby → /play sb");
                        match transfer_to_skyblock(&bot_client_island, &command_queue_island).await
                        {
                            SkyblockTransfer::Arrived => {
                                transfer_stalls = 0;
                                let lines = bot_client_island.get_scoreboard_lines();
                                if sidebar_shows_home(&lines) {
                                    info!("[AFKHandler] /play sb landed on the island");
                                    continue;
                                }
                                if bot_client_island.state() != BotState::Idle {
                                    continue;
                                }
                                info!(
                                    "[AFKHandler] /play sb reached SkyBlock ({}) — sending /is",
                                    current_skyblock_area(&lines).unwrap_or_default()
                                );
                                command_queue_island.enqueue(
                                    CommandType::GoToIsland,
                                    CommandPriority::High,
                                    false,
                                );
                                sleep(Duration::from_secs(15)).await;
                            }
                            SkyblockTransfer::Maintenance => {
                                transfer_stalls = 0;
                            }
                            SkyblockTransfer::Interrupted => {}
                            SkyblockTransfer::Stalled => {
                                transfer_stalls += 1;
                                warn!(
                                    "[AFKHandler] /play sb did not reach SkyBlock ({}/{}) — not sending /is",
                                    transfer_stalls, TRANSFER_STALL_RESTART_AFTER
                                );
                            }
                        }
                    }
                }
            }
        });
    }

    // Heartbeat / stall guard: the bot opens GUI windows constantly during
    // normal operation (bazaar order management, flip purchases, sells, claims).
    // If NOTHING opens a window for STALL_THRESHOLD_SECS the connection is very
    // likely frozen or the bot was silently booted to limbo — the island guard
    // above can't see it because the (stale) scoreboard may still show the
    // island. First try to shake it loose with a rejoin; if the silence persists
    // across STALL_MAX_ATTEMPTS checks, restart the process for a clean session.
    {
        let bot_client_hb = bot_client.clone();
        let command_queue_hb = command_queue.clone();
        let chat_tx_hb = chat_tx.clone();
        tokio::spawn(async move {
            use frikadellen_baf::types::{CommandPriority, CommandType};

            // Seed the heartbeat and let the join/startup workflow finish before
            // we start watching, so startup is never mistaken for a stall.
            mark_activity();
            sleep(Duration::from_secs(STALL_GRACE_SECS)).await;

            let mut attempts: u32 = 0;
            loop {
                sleep(Duration::from_secs(STALL_CHECK_INTERVAL_SECS)).await;

                // A deliberate offline state (web disconnect / rest break) is not
                // a stall — the bot is meant to be idle.
                if bot_client_hb.is_disconnect_requested() {
                    attempts = 0;
                    continue;
                }

                // SkyBlock down for maintenance explains the quiet; the island
                // guard owns that case and it auto-clears.
                if skyblock_in_maintenance() {
                    attempts = 0;
                    continue;
                }

                let idle_secs = secs_since_activity();
                if idle_secs < STALL_THRESHOLD_SECS {
                    attempts = 0;
                    continue;
                }

                attempts += 1;
                let idle_min = idle_secs / 60;
                warn!(
                    "[Heartbeat] No window activity for {}m — stall suspected (attempt {}/{})",
                    idle_min, attempts, STALL_MAX_ATTEMPTS
                );
                let baf_msg = format!(
                    "§f[§4BAF§f]: §cStall suspected — no activity for {}m (attempt {}/{})",
                    idle_min, attempts, STALL_MAX_ATTEMPTS
                );
                print_mc_chat(&baf_msg);
                let _ = chat_tx_hb.send(baf_msg);

                // Soft recovery exhausted — restart the whole process so a fresh
                // session takes over. restart_process() re-execs and never returns.
                if attempts >= STALL_MAX_ATTEMPTS {
                    let baf_msg =
                        "§f[§4BAF§f]: §cRestarting bot — heartbeat detected a period of inactivity"
                            .to_string();
                    print_mc_chat(&baf_msg);
                    let _ = chat_tx_hb.send(baf_msg);
                    error!(
                        "[Heartbeat] Stall unrecovered after {} attempts — restarting process",
                        STALL_MAX_ATTEMPTS
                    );
                    // Give the messages a moment to flush to the panel/log first.
                    sleep(Duration::from_secs(2)).await;
                    restart_process();
                }

                // Soft recovery: force a rejoin. If the connection is alive this
                // reopens windows, which ticks the heartbeat and clears the stall.
                let baf_msg = format!(
                    "§f[§4BAF§f]: §eBot connection restarting — reason: heartbeat inactivity (attempt {}/{})",
                    attempts, STALL_MAX_ATTEMPTS
                );
                print_mc_chat(&baf_msg);
                let _ = chat_tx_hb.send(baf_msg);
                // /lobby → /play sb, then "go home" (friend's island via /visit +
                // slot 11 when visitfriend is active, else /is).
                // /is only when /play sb did not bounce off a maintenance notice:
                // in a lobby it is an unknown command.
                for (cmd, delay) in [("/lobby", 5u64), ("/play sb", 10)] {
                    command_queue_hb.enqueue(
                        CommandType::SendChat {
                            message: cmd.to_string(),
                        },
                        CommandPriority::High,
                        false,
                    );
                    sleep(Duration::from_secs(delay)).await;
                }
                if !skyblock_in_maintenance()
                    && current_skyblock_area(&bot_client_hb.get_scoreboard_lines()).is_some()
                {
                    command_queue_hb.enqueue(CommandType::GoToIsland, CommandPriority::High, false);
                    sleep(Duration::from_secs(15)).await;
                }

                // Give a live session time to open a window (which resets the
                // heartbeat) before the next check, so we don't escalate too fast.
                sleep(Duration::from_secs(STALL_RECOVERY_GRACE_SECS)).await;
            }
        });
    }

    // Automatic account switching timer.
    // When multiple accounts are configured and `multi_switch_time` is set, switch to the
    // next account after the specified number of hours by persisting the next account index
    // and restarting the process.
    // Subtract previously accumulated session time so the timer continues from where
    // it left off after a restart (e.g. humanization break, manual restart, crash).
    if ingame_names.len() > 1 {
        if let Some(switch_hours) = config.multi_switch_time {
            let switch_secs = (switch_hours * 3600.0) as u64;
            let remaining_secs = switch_secs.saturating_sub(previous_session_secs);
            let next_index = (current_account_index + 1) % ingame_names.len();
            let next_name = ingame_names[next_index].clone();
            let index_path = account_index_path.clone();
            let chat_tx_switch = chat_tx.clone();
            let detected_license_switch = detected_cofl_license.clone();
            let ws_switch = ws_client.clone();
            let session_times_path_switch = session_times_path.clone();
            let ign_switch = ingame_name.clone();
            if remaining_secs == 0 {
                info!(
                    "[AccountSwitch] Session time ({:.1}h) already exceeds switch threshold ({:.1}h) — will switch after 30s startup grace",
                    previous_session_secs as f64 / 3600.0, switch_hours
                );
            } else {
                info!(
                    "[AccountSwitch] Will switch from {} to {} in {:.1}h (total {:.1}h, already {:.1}h)",
                    ingame_name, next_name, remaining_secs as f64 / 3600.0,
                    switch_hours, previous_session_secs as f64 / 3600.0
                );
            }
            tokio::spawn(async move {
                // When remaining_secs is 0 (threshold already exceeded), wait
                // 30s to allow the bot to connect and transfer the license.
                let delay = if remaining_secs == 0 {
                    30
                } else {
                    remaining_secs
                };
                sleep(Duration::from_secs(delay)).await;
                info!(
                    "[AccountSwitch] Switch time reached — switching to account {} ({})",
                    next_index + 1,
                    next_name
                );
                // Clear session time for the outgoing account so it starts
                // fresh when this account is used again.
                clear_session_time(&session_times_path_switch, &ign_switch);
                info!("[AccountSwitch] Cleared session time for {}", ign_switch);
                // Mark the incoming account so the next process start begins a
                // fresh session (profit + uptime reset to 0) instead of resuming
                // stale totals when the restart lands inside the quick-restart
                // window.
                frikadellen_baf::session::write_account_switch_marker(&next_name);
                // Transfer the COFL license to the next account before restarting.
                let license_index = detected_license_switch.load(Ordering::Relaxed);
                if license_index > 0 {
                    if let Err(e) = ws_switch.transfer_license(license_index, &next_name).await {
                        warn!("[AccountSwitch] Failed to transfer license: {}", e);
                    }
                    // Give COFL time to process the license transfer before restarting.
                    sleep(Duration::from_secs(3)).await;
                }
                // Persist the next account index so the next process invocation picks it up.
                if let Err(e) = frikadellen_baf::utils::write_atomic(
                    &index_path,
                    next_index.to_string().as_bytes(),
                    false,
                ) {
                    warn!("[AccountSwitch] Failed to write account index: {}", e);
                }
                let baf_msg = format!("§f[§4BAF§f]: §eSwitching to account §b{}§e...", next_name);
                print_mc_chat(&baf_msg);
                let _ = chat_tx_switch.send(baf_msg);
                info!("[AccountSwitch] Restarting process with next account...");
                restart_process();
            });
        }
    }

    // Periodic profit summary webhook every 30 minutes
    if let Some(webhook_url) = config.active_webhook_url() {
        let profit_tracker_webhook = profit_tracker.clone();
        let webhook_url = webhook_url.to_string();
        let name = ingame_name.clone();
        let started = std::time::Instant::now();
        let prev_secs_summary = previous_session_secs;
        let ws_client_summary = ws_client.clone();
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(30 * 60)).await;
                let uptime = prev_secs_summary + started.elapsed().as_secs();

                // Refresh Coflnet's REALIZED total before reporting. It is
                // otherwise only requested after a sale, so a quiet half-hour
                // would report a stale number next to live totals.
                // Finder-primary setups have no Coflnet to ask, so the realized
                // field is simply omitted there.
                if !ws_client_summary.is_finder() {
                    let days = uptime as f64 / SECS_PER_DAY;
                    if days >= 0.01 {
                        let args = format!("{} {:.4}", name, days);
                        let message = serde_json::json!({
                            "type": "profit",
                            "data": serde_json::json!(args).to_string(),
                        })
                        .to_string();
                        if let Err(e) = ws_client_summary.send_message(&message).await {
                            tracing::warn!("[CoflProfit] Summary refresh failed: {}", e);
                        } else {
                            // The reply arrives as a chat message on the event
                            // loop; give it a moment to land before reading.
                            sleep(Duration::from_secs(8)).await;
                        }
                    }
                }

                let (ah, bz) = profit_tracker_webhook.totals();
                let realized = profit_tracker_webhook.realized_ah();
                frikadellen_baf::webhook::send_webhook_profit_summary(
                    &name,
                    ah,
                    bz,
                    realized,
                    uptime,
                    profit_tracker_webhook.profit_seconds(uptime),
                    &webhook_url,
                )
                .await;
            }
        });
    }

    // ── Stealth day state ─────────────────────────────────────────────────────
    // Online minutes are spent against a per-day budget so the account logs
    // off for the night instead of running a marathon. Shared between the 60s
    // uptime tick below (which spends it) and the rest-break scheduler (which
    // ends the day once it is gone). None = stealth off, nothing to track.
    let stealth_day: Option<frikadellen_baf::stealth::SharedTracker> = if config.stealth_enabled {
        Some(frikadellen_baf::stealth::share(
            frikadellen_baf::stealth::StealthTracker::load(
                &ingame_name,
                unix_now(),
                config.stealth_daily_online_minutes.saturating_mul(60),
            ),
        ))
    } else {
        None
    };

    // Periodic session-time persistence — save the accumulated running time for
    // this account every 60 seconds so a crash or kill preserves most of the data.
    // Profit totals are saved in the same tick: previously they were only written
    // on humanization rest breaks, so any other restart reset profit to 0 while
    // uptime survived.
    {
        let session_times_path_save = session_times_path.clone();
        let ign_save = ingame_name.clone();
        let started_save = std::time::Instant::now();
        let prev_secs_save = previous_session_secs;
        let profit_tracker_save = profit_tracker.clone();
        let profit_path_save = profit_path.clone();
        let flip_tracker_save = flip_tracker.clone();
        let flip_tracker_path_save = flip_tracker_path.clone();
        let stealth_save = stealth_day.clone();
        tokio::spawn(async move {
            let mut counted_secs = prev_secs_save;
            loop {
                sleep(Duration::from_secs(60)).await;
                let total_secs = prev_secs_save + started_save.elapsed().as_secs();
                // Only time spent ONLINE counts against the day: the delta
                // since the last tick happened while the connection was up,
                // whereas `total_secs` carries uptime from earlier days too.
                let delta = total_secs.saturating_sub(counted_secs);
                counted_secs = total_secs;
                // Some of these wait for the disk: hand the other tasks on this
                // worker (flips, buys) to another thread meanwhile.
                tokio::task::block_in_place(|| {
                    if let Some(day) = &stealth_save {
                        if delta > 0 {
                            frikadellen_baf::stealth::lock(day).add_spent(delta);
                        }
                    }
                    save_session_time(&session_times_path_save, &ign_save, total_secs);
                    save_profit_stats(&profit_path_save, &ign_save, &profit_tracker_save);
                    // Same tick as profit: a kill -9 must not cost the sell-time
                    // baselines of everything currently listed.
                    save_flip_tracker(&flip_tracker_path_save, &ign_save, &flip_tracker_save);
                });
            }
        });
    }

    // ── Bazaar webhook digest flusher ─────────────────────────────
    // Consolidate placed/collected/cancelled bazaar order webhooks into ONE
    // embed per minute instead of one embed per order action (less spammy).
    if let Some(url) = config.active_bazaar_webhook_url() {
        frikadellen_baf::webhook::spawn_bazaar_digest_flusher(
            url.to_string(),
            ingame_name.clone(),
            // One post per 10 minutes; the order status in it is refreshed by
            // every order check (about once a minute).
            600,
        );
    }

    // ── Finder flip-feed webhook flusher ──────────────────────────
    // Opt-in: when `finder_flip_webhook_url` is set, EVERY flip the private
    // finder finds is posted there in batches (bought or not, before any
    // gating). Empty = feature off, nothing is queued or posted.
    if let Some(url) = config.active_finder_flip_webhook_url() {
        frikadellen_baf::webhook::spawn_found_flip_flusher(url.to_string());
    }

    // ── Human-like rest breaks ───────────────────────────────────
    // When enabled, periodically disconnect from the server for a randomized
    // duration, then restart the process to reconnect.
    // Session time is saved right before restart so it is preserved across
    // the break — the account-switching timer is NOT reset.
    //
    // Stealth mode swaps this nap-shaped cadence for session pacing: online
    // spans and offline gaps drawn from their own ranges, plus a daily online
    // budget that closes the day with a real night off instead of another nap.
    if config.humanization_enabled || config.stealth_enabled {
        let stealth = config.stealth_enabled;
        let stealth_day_sched = stealth_day.clone();
        let chat_tx_human = chat_tx.clone();
        let ign_human = ingame_name.clone();
        let webhook_url_human = config.active_webhook_url().map(|s| s.to_string());
        let session_times_path_human = session_times_path.clone();
        let prev_secs_human = previous_session_secs;
        let started_human = std::time::Instant::now();
        let macro_paused_human = macro_paused.clone();
        // For a real break we must also stop *flips* coming in, not just drop the
        // Minecraft connection: pause flip intake and clear the queue so nothing
        // is dispatched before the process restarts into its offline break wait.
        let flip_intake_paused_human = flip_intake_paused.clone();
        let command_queue_human = command_queue.clone();
        let profit_tracker_human = profit_tracker.clone();
        let profit_path_human = profit_path.clone();
        let flip_tracker_human = flip_tracker.clone();
        let flip_tracker_path_human = flip_tracker_path.clone();
        let (min_interval, max_interval, min_break, max_break) = if stealth {
            let min_online = config.stealth_min_session_minutes.max(5); // floor at 5 min
            let max_online = config.stealth_max_session_minutes.max(min_online + 1);
            let min_offline = config.stealth_min_break_minutes.max(5); // floor at 5 min
            let max_offline = config.stealth_max_break_minutes.max(min_offline + 1);
            (min_online, max_online, min_offline, max_offline)
        } else {
            let min_interval = config.humanization_min_interval_minutes.max(5); // floor at 5 min
            let max_interval = config
                .humanization_max_interval_minutes
                .max(min_interval + 1);
            let min_break = config.humanization_min_break_minutes.max(1); // floor at 1 min
            let max_break = config.humanization_max_break_minutes.max(min_break + 1);
            (min_interval, max_interval, min_break, max_break)
        };
        if stealth {
            info!(
                "[Stealth] Session pacing: {}-{}m online, {}-{}m offline, daily budget {}m ±9%{}",
                min_interval,
                max_interval,
                min_break,
                max_break,
                config.stealth_daily_online_minutes,
                if config.stealth_daily_online_minutes == 0 {
                    " (no cap)"
                } else {
                    ""
                }
            );
            if config.stealth_daily_online_minutes > 0 {
                let base = frikadellen_baf::stealth::night_base_secs(&ingame_name);
                info!(
                    "[Stealth] Nights start around {:02}:{:02} UTC (±45m), {}-{}h long",
                    base / 3600,
                    base % 3600 / 60,
                    frikadellen_baf::stealth::NIGHT_MIN_SECS / 3600,
                    frikadellen_baf::stealth::NIGHT_MAX_SECS / 3600
                );
            }
        } else {
            info!(
                "[Humanization] Enabled — interval {}-{}m, break {}-{}m",
                min_interval, max_interval, min_break, max_break
            );
        }
        tokio::spawn(async move {
            use rand::Rng;

            // How long this online span runs: triangular under stealth so the
            // draws cluster mid-range, uniform for plain humanization.
            let mut interval_secs = if stealth {
                frikadellen_baf::stealth::sample_range(min_interval * 60, max_interval * 60)
            } else {
                let mut rng = rand::rng();
                rng.random_range(min_interval * 60..=max_interval * 60)
            };
            // A restart in the middle of a span (deploy, crash) goes on with it.
            // Drawing a new one made spans longer than the configured maximum.
            // After a break the old span is history.
            if let (false, Some(day)) = (after_rest_break, stealth_day_sched.as_ref()) {
                let left = frikadellen_baf::stealth::lock(day)
                    .resume_span_secs(unix_now(), max_interval * 60);
                if let Some(secs) = left {
                    info!("[Stealth] Restarted during an online span — going on with it");
                    interval_secs = secs;
                }
            }
            // Never start a span that would run past today's allowance: the day
            // ends when the budget runs out, not one whole span later. A disabled
            // budget (0) reports a huge remainder and leaves the span alone.
            // Never below one minimum session either: a span cut to the last
            // seconds of the budget is a 6 s login that the 60 s uptime tick
            // never counts, so the day could never close (see day_is_over).
            // With a daily cap the span also ends where the account's night
            // window starts (wall-clock nights, see stealth::night_of_day).
            let min_session_secs = min_interval * 60;
            let mut night_start: Option<u64> = None;
            if let Some(day) = &stealth_day_sched {
                let guard = frikadellen_baf::stealth::lock(day);
                if guard.cap_enabled() {
                    let now = unix_now();
                    let night = frikadellen_baf::stealth::current_or_next_night(guard.ign(), now);
                    night_start = Some(night.start_unix);
                    interval_secs = frikadellen_baf::stealth::plan_span_secs(
                        interval_secs,
                        guard.remaining_secs(),
                        min_session_secs,
                        now,
                        night,
                    );
                } else {
                    interval_secs = frikadellen_baf::stealth::plan_online_secs(
                        interval_secs,
                        guard.remaining_secs(),
                        min_session_secs,
                    );
                }
            }
            if let Some(start) = night_start {
                info!(
                    "[Stealth] Night window starts {}",
                    frikadellen_baf::stealth::utc_hhmm(start)
                );
            }
            if stealth {
                info!(
                    "[Stealth] Online for the next {:.1}m",
                    interval_secs as f64 / 60.0
                );
            } else {
                info!(
                    "[Humanization] Next rest break in {:.1}m",
                    interval_secs as f64 / 60.0
                );
            }
            if let Some(day) = &stealth_day_sched {
                tokio::task::block_in_place(|| {
                    frikadellen_baf::stealth::lock(day).set_span_end(unix_now() + interval_secs)
                });
            }
            sleep(Duration::from_secs(interval_secs)).await;

            // If the macro is paused by the user, wait until it's unpaused
            // before starting the rest break.  This prevents the scheduler
            // from overriding the user's manual pause.
            if macro_paused_human.load(std::sync::atomic::Ordering::Relaxed) {
                info!("[Humanization] Macro is paused — deferring rest break until resumed");
                loop {
                    sleep(Duration::from_secs(5)).await;
                    if !macro_paused_human.load(std::sync::atomic::Ordering::Relaxed) {
                        info!("[Humanization] Macro resumed — proceeding with rest break");
                        break;
                    }
                }
            }

            // Pick the offline gap. A stealth day that already spent its
            // budget does not get another nap: it ends with the night. So does
            // a day whose next nap plus one more session would run into the
            // account's night window. Either way the night ends when the
            // window ends, so every day starts at about the same clock time.
            // Naps are paced so the rest of the budget fits before the night.
            // When a nap would run into the night window, the session plays
            // on until the window starts (BreakPlan::PlayOn) and plans again.
            let mut day_over_spent: Option<u64> = None;
            let break_secs = loop {
                let plan = if let Some(day) = &stealth_day_sched {
                    let guard = frikadellen_baf::stealth::lock(day);
                    if guard.cap_enabled() {
                        let now = unix_now();
                        let night =
                            frikadellen_baf::stealth::current_or_next_night(guard.ign(), now);
                        let max_nap = frikadellen_baf::stealth::paced_max_break_secs(
                            min_break * 60,
                            max_break * 60,
                            night.start_unix.saturating_sub(now),
                            guard.remaining_secs(),
                            (min_interval + max_interval) * 30,
                        );
                        let nap = frikadellen_baf::stealth::draw_nap_secs(min_break * 60, max_nap);
                        let plan = frikadellen_baf::stealth::plan_break(
                            now,
                            night,
                            guard.day_is_over(min_session_secs),
                            nap,
                            min_session_secs,
                            min_break * 60,
                            guard.remaining_secs(),
                        );
                        if matches!(plan, frikadellen_baf::stealth::BreakPlan::Night(_)) {
                            day_over_spent = Some(guard.spent_secs());
                        }
                        plan
                    } else {
                        frikadellen_baf::stealth::BreakPlan::Short(
                            frikadellen_baf::stealth::sample_range(min_break * 60, max_break * 60),
                        )
                    }
                } else {
                    let mut rng = rand::rng();
                    frikadellen_baf::stealth::BreakPlan::Short(
                        rng.random_range(min_break * 60..=max_break * 60),
                    )
                };
                match plan {
                    frikadellen_baf::stealth::BreakPlan::Short(secs)
                    | frikadellen_baf::stealth::BreakPlan::Night(secs) => break secs,
                    frikadellen_baf::stealth::BreakPlan::PlayOn(secs) => {
                        info!(
                            "[Stealth] No nap this close to the night — online {:.1}m more, until {}",
                            secs as f64 / 60.0,
                            frikadellen_baf::stealth::utc_hhmm(unix_now() + secs)
                        );
                        if let Some(day) = &stealth_day_sched {
                            tokio::task::block_in_place(|| {
                                frikadellen_baf::stealth::lock(day).set_span_end(unix_now() + secs)
                            });
                        }
                        sleep(Duration::from_secs(secs)).await;
                    }
                }
            };
            if let Some(spent) = day_over_spent {
                info!(
                    "[Stealth] Day over ({:.1}h online) — logging off for the night, {:.1}h until {}",
                    spent as f64 / 3600.0,
                    break_secs as f64 / 3600.0,
                    frikadellen_baf::stealth::utc_hhmm(unix_now() + break_secs)
                );
            } else if stealth {
                info!(
                    "[Stealth] Offline for the next {:.1}m — disconnecting from server",
                    break_secs as f64 / 60.0
                );
            } else {
                info!(
                    "[Humanization] Starting rest break ({:.1}m) — disconnecting from server",
                    break_secs as f64 / 60.0
                );
            }

            // Notify via webhook
            if let Some(ref url) = webhook_url_human {
                frikadellen_baf::webhook::send_webhook_rest_break_start(
                    &ign_human, break_secs, url,
                )
                .await;
            }

            // Notify chat
            let baf_msg = if day_over_spent.is_some() {
                format!(
                    "§f[§4BAF§f]: §e🌙 Logging off for the night ({:.1}h). Disconnecting...",
                    break_secs as f64 / 3600.0
                )
            } else {
                format!(
                    "§f[§4BAF§f]: §e😴 Taking a rest break ({:.0}m). Disconnecting...",
                    break_secs as f64 / 60.0
                )
            };
            print_mc_chat(&baf_msg);
            let _ = chat_tx_human.send(baf_msg);

            // Roll the day over at the same moment the break marker is written
            // (first thing in take_rest_break_and_restart), with no await in
            // between: a crash anywhere earlier leaves the spent
            // budget in place, so the next start still closes the day instead of
            // trading the reset night for a fresh allowance.
            if let (Some(_), Some(day)) = (day_over_spent, stealth_day_sched.as_ref()) {
                tokio::task::block_in_place(|| {
                    frikadellen_baf::stealth::lock(day).start_new_day(unix_now(), break_secs)
                });
            }

            let total_secs = prev_secs_human + started_human.elapsed().as_secs();
            take_rest_break_and_restart(
                &ign_human,
                break_secs,
                &macro_paused_human,
                &flip_intake_paused_human,
                &command_queue_human,
                &profit_tracker_human,
                &profit_path_human,
                &flip_tracker_human,
                &flip_tracker_path_human,
                &session_times_path_human,
                total_secs,
                false,
            )
            .await;
        });
    }

    // ── Short in-session pauses ──────────────────────────────────────────────
    // A person at the keyboard looks away now and then. Every 30-60 min the
    // bot stops bazaar work for 1-3 min; AH buys, listing and claiming keep
    // going (glancing at a flip and buying it is what a player does, and it is
    // where the profit is). The command processor holds the other commands
    // until the pause is over.
    if config.humanization_enabled || config.stealth_enabled {
        tokio::spawn(async move {
            loop {
                let (gap, len) = frikadellen_baf::stealth::next_micro_pause();
                sleep(Duration::from_secs(gap)).await;
                frikadellen_baf::stealth::begin_micro_pause(len);
                info!(
                    "[Humanization] Short pause for {:.1}m — no bazaar, listing or claim GUIs; AH buys stay on",
                    len as f64 / 60.0
                );
                sleep(Duration::from_secs(len)).await;
                // The quiet was deliberate: do not let the stall guard count it.
                mark_activity();
                info!("[Humanization] Short pause over — resuming bazaar and listing work");
            }
        });
    }

    // ── Break on demand (web panel button) ──────────────────────────────────
    // Always-on executor for break requests from the panel's Rest Break
    // button, so a manual break works even with scheduled humanization
    // breaks disabled. `minutes == 0` picks a random length from the
    // humanization config range. Unlike the scheduler it does NOT defer
    // while the macro is paused: an explicit request starts the break now.
    {
        let chat_tx_break = chat_tx.clone();
        let ign_break = ingame_name.clone();
        let webhook_url_break = config.active_webhook_url().map(|s| s.to_string());
        let session_times_path_break = session_times_path.clone();
        let prev_secs_break = previous_session_secs;
        let started_break = std::time::Instant::now();
        let macro_paused_break = macro_paused.clone();
        let flip_intake_paused_break = flip_intake_paused.clone();
        let command_queue_break = command_queue.clone();
        let profit_tracker_break = profit_tracker.clone();
        let profit_path_break = profit_path.clone();
        let flip_tracker_break = flip_tracker.clone();
        let flip_tracker_path_break = flip_tracker_path.clone();
        let min_break_demand = config.humanization_min_break_minutes.max(1);
        let max_break_demand = config
            .humanization_max_break_minutes
            .max(min_break_demand + 1);
        tokio::spawn(async move {
            use rand::Rng;
            // The restart path diverges, so this channel handles exactly one request.
            if let Some(minutes) = rest_break_rx.recv().await {
                let break_secs = if minutes > 0 {
                    minutes.saturating_mul(60)
                } else {
                    let mut rng = rand::rng();
                    rng.random_range(min_break_demand * 60..=max_break_demand * 60)
                };
                info!(
                    "[Humanization] Rest break requested from the web panel ({:.1}m)",
                    break_secs as f64 / 60.0
                );
                if let Some(ref url) = webhook_url_break {
                    frikadellen_baf::webhook::send_webhook_rest_break_start(
                        &ign_break, break_secs, url,
                    )
                    .await;
                }
                let baf_msg = format!(
                    "§f[§4BAF§f]: §e😴 Rest break from the panel ({:.0}m). Disconnecting...",
                    break_secs as f64 / 60.0
                );
                print_mc_chat(&baf_msg);
                let _ = chat_tx_break.send(baf_msg);
                let total_secs = prev_secs_break + started_break.elapsed().as_secs();
                take_rest_break_and_restart(
                    &ign_break,
                    break_secs,
                    &macro_paused_break,
                    &flip_intake_paused_break,
                    &command_queue_break,
                    &profit_tracker_break,
                    &profit_path_break,
                    &flip_tracker_break,
                    &flip_tracker_path_break,
                    &session_times_path_break,
                    total_secs,
                    false,
                )
                .await;
            }
        });
    }

    // ── Maintenance offline ─────────────────────────────────────────────────
    // On Hypixel's maintenance notice, leave the server the same way a rest
    // break does: save state, write a marker, restart. The fresh process waits
    // on status.hypixel.net with no Minecraft connection (see
    // `wait_out_maintenance`) and only connects once SkyBlock is back.
    {
        let ign_maint = ingame_name.clone();
        let webhook_url_maint = config.active_webhook_url().map(|s| s.to_string());
        let session_times_path_maint = session_times_path.clone();
        let prev_secs_maint = previous_session_secs;
        let started_maint = std::time::Instant::now();
        let macro_paused_maint = macro_paused.clone();
        let flip_intake_paused_maint = flip_intake_paused.clone();
        let command_queue_maint = command_queue.clone();
        let profit_tracker_maint = profit_tracker.clone();
        let profit_path_maint = profit_path.clone();
        let flip_tracker_maint = flip_tracker.clone();
        let flip_tracker_path_maint = flip_tracker_path.clone();
        tokio::spawn(async move {
            use rand::Rng;
            // The restart path diverges, so this handles exactly one notice.
            if maintenance_rx.recv().await.is_some() {
                // Read the notice, then log off, like a person would. Also
                // lets the chat line reach the panel before the restart.
                let linger = rand::rng().random_range(5..=20u64);
                sleep(Duration::from_secs(linger)).await;
                if let Some(ref url) = webhook_url_maint {
                    frikadellen_baf::webhook::send_webhook_maintenance_offline(&ign_maint, url)
                        .await;
                }
                let total_secs = prev_secs_maint + started_maint.elapsed().as_secs();
                take_rest_break_and_restart(
                    &ign_maint,
                    MAINTENANCE_MAX_OFFLINE_SECS,
                    &macro_paused_maint,
                    &flip_intake_paused_maint,
                    &command_queue_maint,
                    &profit_tracker_maint,
                    &profit_path_maint,
                    &flip_tracker_maint,
                    &flip_tracker_path_maint,
                    &session_times_path_maint,
                    total_secs,
                    true,
                )
                .await;
            }
        });
    }

    // ── Finder auto-lister ───────────────────────────────────────────────────
    // Finder-only mode: COFL never sends createAuction, so upload our inventory
    // to the finder every minute and list whatever it prices (its listing
    // recommendation). Covers freshly-bought items AND reclaimed expired
    // auctions (both land back in inventory). Own role=lister connection so the
    // finder never routes flips here.
    {
        let finder_list_url = config
            .finder_ws_url
            .clone()
            .filter(|u| !u.trim().is_empty())
            .or_else(|| {
                config
                    .multisocket_urls
                    .iter()
                    .map(|u| u.trim().to_string())
                    .find(|u| !u.is_empty() && !u.contains("coflnet") && !u.contains("/modsocket"))
            });
        if config.finder_auto_list {
            if let Some(url) = finder_list_url {
                let token = config.finder_ws_token.clone().unwrap_or_default();
                let bc = bot_client.clone();
                let queue = command_queue.clone();
                let dur = config.auction_duration_hours;
                let config_relist = config.clone();
                let force_notify = force_list_notify.clone();
                let flip_tracker_list = flip_tracker.clone();
                tokio::spawn(async move {
                    use futures::{SinkExt, StreamExt};
                    // Per item-name cooldown so we don't re-instruct while a
                    // listing is still in flight (item leaves inventory once listed).
                    let mut listed_recently: std::collections::HashMap<String, std::time::Instant> =
                        std::collections::HashMap::new();
                    let mut backoff = 5u64;
                    loop {
                        // Explicit "/" path: a bare-authority ws URL makes the
                        // handshake line "GET ?role=… HTTP/1.1", which strict
                        // HTTP parsers (the finder's Node server) reject as 400.
                        let full = if token.is_empty() {
                            format!("{}/?role=lister", url.trim_end_matches('/'))
                        } else {
                            format!("{}/?role=lister&token={}", url.trim_end_matches('/'), token)
                        };
                        match tokio_tungstenite::connect_async(&full).await {
                            Ok((mut stream, _)) => {
                                info!("[FinderList] Connected to finder for auto-listing: {}", url);
                                backoff = 5;
                                // Event-driven: upload the moment an AH slot frees
                                // (sold auction claimed / expired reclaim) or the
                                // inventory content changes (new buy landed), with a
                                // 60s fallback. 10s tick keeps reactions prompt
                                // without hammering the finder.
                                let mut upload =
                                    tokio::time::interval(std::time::Duration::from_secs(10));
                                let mut last_auction_count = usize::MAX;
                                let mut last_inv_hash = 0u64;
                                let mut last_upload = std::time::Instant::now()
                                    - std::time::Duration::from_secs(3600);
                                loop {
                                    tokio::select! {
                                        _ = upload.tick() => {
                                            // No point pricing when nothing can be listed.
                                            if bc.is_auction_at_limit() || bc.is_auction_slot_blocked() { continue; }
                                            let Some(inv) = bc.get_cached_inventory_json() else { continue };
                                            let count = bc.active_auction_count();
                                            let slot_freed = count < last_auction_count;
                                            last_auction_count = count;
                                            let inv_hash = {
                                                use std::hash::{Hash, Hasher};
                                                let mut h = std::collections::hash_map::DefaultHasher::new();
                                                inv.hash(&mut h);
                                                h.finish()
                                            };
                                            let inv_changed = inv_hash != last_inv_hash;
                                            let stale = last_upload.elapsed() >= std::time::Duration::from_secs(60);
                                            // Debounce content-only changes a little.
                                            if !(slot_freed || stale || (inv_changed && last_upload.elapsed() >= std::time::Duration::from_secs(15))) {
                                                continue;
                                            }
                                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&inv) {
                                                let items = v.get("slots").cloned().unwrap_or(serde_json::json!([]));
                                                let msg = serde_json::json!({ "type": "inventory", "items": items }).to_string();
                                                if stream.send(tokio_tungstenite::tungstenite::Message::Text(msg)).await.is_err() {
                                                    break;
                                                }
                                                last_inv_hash = inv_hash;
                                                last_upload = std::time::Instant::now();
                                                if slot_freed && !stale {
                                                    info!("[FinderList] AH slot freed ({} active) — asking finder for listing suggestions", count);
                                                } else if inv_changed && !stale {
                                                    info!("[FinderList] Inventory changed — asking finder for listing suggestions");
                                                }
                                            }
                                        }
                                        _ = force_notify.notified() => {
                                            // `/trex sellinv`: immediate forced upload — the finder
                                            // drops its confidence gate and reports unlistable items.
                                            if let Some(inv) = bc.get_cached_inventory_json() {
                                                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&inv) {
                                                    let items = v.get("slots").cloned().unwrap_or(serde_json::json!([]));
                                                    let msg = serde_json::json!({ "type": "inventory", "items": items, "force": true }).to_string();
                                                    info!("[FinderList] Force-sell: uploading inventory to finder");
                                                    listed_recently.clear(); // force = re-instruct everything
                                                    if stream.send(tokio_tungstenite::tungstenite::Message::Text(msg)).await.is_err() {
                                                        break;
                                                    }
                                                    last_upload = std::time::Instant::now();
                                                }
                                            } else {
                                                warn!("[FinderList] Force-sell requested but no cached inventory yet");
                                            }
                                        }
                                        m = stream.next() => {
                                            let txt = match m {
                                                Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t))) => t,
                                                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | Some(Err(_)) | None => break,
                                                _ => continue,
                                            };
                                            let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else { continue };
                                            if v.get("type").and_then(|t| t.as_str()) != Some("listInstructions") { continue; }
                                            // Force responses explain every skipped item — surface that.
                                            if let Some(sk) = v.get("skipped").and_then(|s| s.as_array()) {
                                                for s in sk {
                                                    let name = s.get("name").and_then(|x| x.as_str()).unwrap_or("?");
                                                    let reason = s.get("reason").and_then(|x| x.as_str()).unwrap_or("unpriceable");
                                                    let clean = frikadellen_baf::utils::remove_minecraft_colors(name);
                                                    frikadellen_baf::logging::print_mc_chat(&format!("§f[§4BAF§f]: §eWon't list §f{}§e — {}", clean, reason));
                                                    info!("[FinderList] Won't list \"{}\" — {}", clean, reason);
                                                }
                                            }
                                            let Some(items) = v.get("items").and_then(|i| i.as_array()) else { continue };
                                            listed_recently.retain(|_, t| t.elapsed() < std::time::Duration::from_secs(300));
                                            for it in items {
                                                let name = match it.get("name").and_then(|x| x.as_str()) { Some(n) => n.to_string(), None => continue };
                                                let item_id = it.get("id").and_then(|x| x.as_str()).unwrap_or("");
                                                let clean = frikadellen_baf::utils::remove_minecraft_colors(&name);
                                                let (blk_finder, blk_profit) = tracked_finder_profit(&flip_tracker_list, &name);
                                                if let Some(reason) = config_relist.relist_block_reason(
                                                    (!item_id.is_empty()).then_some(item_id),
                                                    blk_finder.as_deref(),
                                                    blk_profit,
                                                ) {
                                                    info!("[FinderList] Won't list \"{}\" — {}", clean, reason);
                                                    frikadellen_baf::logging::print_mc_chat(&format!(
                                                        "§f[§4BAF§f]: §eWon't list §f{}§e — {}",
                                                        clean, reason
                                                    ));
                                                    continue;
                                                }
                                                let list_at = it.get("listAt").and_then(|x| x.as_u64()).unwrap_or(0);
                                                if list_at == 0 { continue; }
                                                if listed_recently.contains_key(&clean) { continue; }
                                                listed_recently.insert(clean.clone(), std::time::Instant::now());
                                                info!("[FinderList] Listing \"{}\" at finder price {}", clean, list_at);
                                                queue.enqueue(
                                                    frikadellen_baf::types::CommandType::SellToAuction {
                                                        item_name: clean.clone(),
                                                        starting_bid: list_at,
                                                        duration_hours: dur,
                                                        item_slot: None,
                                                        item_id: None,
                                                        priced_count: frikadellen_baf::types::list_instruction_count(it),
                                                    },
                                                    frikadellen_baf::types::CommandPriority::Normal,
                                                    false,
                                                );
                                                // -- Report listing to finder ---------------------
                                                // Send itemUuid and flipUuid so the finder can
                                                // update its self-listing guard and listing UUIDs.
                                                let item_uuid = it.get("uuid").and_then(|x| x.as_str()).map(String::from);
                                                let flip_uuid = {
                                                    let needle = clean.to_lowercase();
                                                    // Access the entry while the guard is alive and clone the
                                                    // uuid out — a reference into the map can't outlive the lock.
                                                    flip_tracker_list.lock().ok()
                                                        .and_then(|ft| ft.get(&needle).and_then(|entry| entry.0.uuid.clone()))
                                                };
                                                let listed_msg = serde_json::json!({
                                                    "type": "listed",
                                                    "auctionUuid": null,
                                                    "itemUuid": item_uuid,
                                                    "flipUuid": flip_uuid,
                                                    "itemName": &clean,
                                                }).to_string();
                                                let _ = stream.send(tokio_tungstenite::tungstenite::Message::Text(listed_msg)).await;
                                            }
                                        }
                                    }
                                }
                                warn!("[FinderList] Disconnected — reconnecting...");
                            }
                            Err(e) => {
                                warn!("[FinderList] Connect failed: {} (retry {}s)", e, backoff)
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                        backoff = (backoff * 2).min(60);
                    }
                });
            }
        }
    }

    // Keep the application running
    info!("BAF is now running. Type commands below or press Ctrl+C to exit.");

    // Wait until Ctrl+C (SIGINT) is received
    tokio::signal::ctrl_c().await?;
    info!("Received Ctrl+C — shutting down BAF...");
    // Save final session time and profit before exit.
    let total_secs = previous_session_secs + session_start.elapsed().as_secs();
    save_session_time(&session_times_path, &ingame_name, total_secs);
    save_profit_stats(&profit_path, &ingame_name, &profit_tracker);
    info!(
        "[SessionTime] Saved final session time for {}: {}s ({:.2}h)",
        ingame_name,
        total_secs,
        total_secs as f64 / 3600.0
    );
    frikadellen_baf::logging::exit_process(0);
}

#[cfg(test)]
mod tests {

    fn test_buy() -> frikadellen_baf::types::CommandType {
        frikadellen_baf::types::CommandType::PurchaseAuction {
            flip: frikadellen_baf::types::Flip {
                item_name: "Diamond".into(),
                starting_bid: 800,
                target: 1000,
                finder: None,
                profit_perc: None,
                purchase_at_ms: None,
                uuid: Some("abc".into()),
                list_at: None,
                received_at: None,
            },
        }
    }

    #[test]
    fn a_buy_timeout_covers_the_wait_for_its_bed() {
        use super::purchase_timeout_secs as timeout;
        let now = 1_772_456_420_000;
        assert_eq!(timeout(None, now), 10);
        // Not a bed: purchaseAt is in the past.
        assert_eq!(timeout(Some(now - 5_000), now), 10);
        assert_eq!(timeout(Some(now + 16_600), now), 27);
        // A nonsense timestamp cannot block the queue.
        assert_eq!(timeout(Some(i64::MAX), now), 35);
    }

    #[test]
    fn only_the_way_back_runs_in_limbo() {
        use frikadellen_baf::types::CommandType;
        let chat = |message: &str| CommandType::SendChat {
            message: message.to_string(),
        };
        assert!(super::runs_in_limbo(&chat("/lobby")));
        assert!(super::runs_in_limbo(&chat("/play sb")));
        assert!(super::runs_in_limbo(&CommandType::GoToIsland));
        assert!(!super::runs_in_limbo(&chat("/tip someone megawalls")));
        assert!(!super::runs_in_limbo(&CommandType::ClaimSoldItem));
        assert!(!super::runs_in_limbo(&test_buy()));
    }

    #[test]
    fn a_short_pause_holds_gui_work_but_not_ah_buys() {
        use frikadellen_baf::types::CommandType;
        assert!(super::runs_during_short_pause(&test_buy()));
        assert!(super::runs_during_short_pause(&CommandType::GoToIsland));
        // Claims keep running so the inventory never fills up during a pause.
        assert!(super::runs_during_short_pause(&CommandType::ClaimSoldItem));
        assert!(super::runs_during_short_pause(
            &CommandType::ClaimPurchasedItem
        ));
        assert!(!super::runs_during_short_pause(
            &CommandType::ManageOrders {
                cancel_open: false,
                target_item: None,
            }
        ));
    }

    #[tokio::test]
    async fn rest_wakes_immediately_when_a_buy_is_queued() {
        let q = frikadellen_baf::state::CommandQueue::new();
        let q2 = q.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            q2.enqueue(
                test_buy(),
                frikadellen_baf::types::CommandPriority::Critical,
                false,
            );
        });
        let started = std::time::Instant::now();
        assert!(
            super::rest_unless_critical(&q, 2_000).await,
            "rest should be cut short"
        );
        let waited = started.elapsed();
        assert!(
            waited < std::time::Duration::from_millis(200),
            "buy should be picked up right away, waited {waited:?}"
        );
    }

    #[tokio::test]
    async fn rest_runs_full_length_without_a_buy() {
        let q = frikadellen_baf::state::CommandQueue::new();
        let started = std::time::Instant::now();
        assert!(!super::rest_unless_critical(&q, 60).await);
        assert!(started.elapsed() >= std::time::Duration::from_millis(60));
    }

    use super::{
        current_skyblock_area, is_ban_disconnect, is_direct_address, island_guard_route,
        mark_activity, note_maintenance, parse_bz_list_flip_detail, parse_cofl_bz_h_total_profit,
        parse_cofl_profit_response, parse_island_visitor, parse_name_mention, parse_short_number,
        restore_flip_tracker, save_flip_tracker, secs_since_activity,
        should_drop_bazaar_command_during_ah_pause, should_enqueue_periodic_auction_claim,
        sidebar_shows_home, skyblock_in_maintenance, FlipTrackerMap, IslandRoute,
        MAX_TRACKED_FLIP_AGE_SECS,
    };
    use frikadellen_baf::types::{BotState, CommandType};

    #[test]
    fn skyblock_area_from_scoreboard() {
        let lines = vec![
            "SKYBLOCK".to_string(),
            " ⏣ Hub".to_string(),
            "Purse: 1,000".to_string(),
        ];
        assert_eq!(current_skyblock_area(&lines), Some("Hub".to_string()));
        // No area glyph → no area (fall back to the generic notice).
        let no_area = vec!["SKYBLOCK".to_string(), "Purse: 1,000".to_string()];
        assert_eq!(current_skyblock_area(&no_area), None);
    }

    /// Byte-exact sidebar from the live bot, 2026-11-19 17:11 after Hypixel's
    /// "Game Update" evacuation. The icon is U+E067, not ⏣.
    #[test]
    fn skyblock_area_with_resource_pack_glyph() {
        let hub = vec![
            "11/19/26 M24E".to_string(),
            " Early Spring 22nd".to_string(),
            " \u{e067} Village".to_string(),
            "Purse: 368,955,949".to_string(),
            "Objective ⬉".to_string(),
        ];
        assert_eq!(current_skyblock_area(&hub), Some("Village".to_string()));
        assert_eq!(
            island_guard_route(current_skyblock_area(&hub).as_deref(), false),
            IslandRoute::IslandCommand("Village")
        );
        let island = vec![" \u{e067} Your Island".to_string()];
        assert_eq!(
            current_skyblock_area(&island),
            Some("Your Island".to_string())
        );
        assert!(sidebar_shows_home(&island));
        // Colour codes around the glyph do not hide it.
        let coloured = vec![" §7\u{e067} §bHub".to_string()];
        assert_eq!(current_skyblock_area(&coloured), Some("Hub".to_string()));
        // The main lobby sidebar has no area line.
        let lobby = vec![
            "Rank: Default".to_string(),
            "Lobby: 1".to_string(),
            "www.hypixel.net".to_string(),
        ];
        assert_eq!(current_skyblock_area(&lobby), None);
        // A bare glyph with no name is not an area.
        assert_eq!(current_skyblock_area(&[" \u{e067} ".to_string()]), None);
    }

    #[test]
    fn island_guard_sends_is_only_from_inside_skyblock() {
        // In the Hub after an evacuation: a plain /is, no server hop.
        assert_eq!(
            island_guard_route(Some("Hub"), false),
            IslandRoute::IslandCommand("Hub")
        );
        // Main lobby or limbo: no ⏣ area, so rejoin SkyBlock first.
        assert_eq!(island_guard_route(None, false), IslandRoute::PlaySkyblock);
        // The last /is from "Hub" did not land (stale sidebar): rejoin instead
        // of sending /is again.
        assert_eq!(
            island_guard_route(Some("Hub"), true),
            IslandRoute::PlaySkyblock
        );
    }

    #[test]
    fn home_is_the_own_island_sidebar() {
        let island = vec!["SKYBLOCK".to_string(), " ⏣ Your Island".to_string()];
        assert!(sidebar_shows_home(&island));
        let hub = vec!["SKYBLOCK".to_string(), " ⏣ Hub".to_string()];
        assert!(!sidebar_shows_home(&hub));
        let lobby = vec!["Rank: Default".to_string(), "Achievements: 0".to_string()];
        assert!(!sidebar_shows_home(&lobby));
    }

    #[test]
    fn maintenance_flag_sets_and_transitions_once() {
        // First maintenance line transitions up→down (should notify).
        assert!(note_maintenance());
        assert!(skyblock_in_maintenance());
        // A repeat while still down does NOT re-transition (no duplicate notify).
        assert!(!note_maintenance());
        assert!(skyblock_in_maintenance());
    }

    #[test]
    fn activity_heartbeat_seeds_and_stays_fresh() {
        // Before seeding, 0 elapsed means "never stalled".
        // After marking, elapsed is small (well under the stall threshold).
        mark_activity();
        assert!(secs_since_activity() < super::STALL_THRESHOLD_SECS);
    }

    #[test]
    fn island_visitor_with_rank() {
        assert_eq!(
            parse_island_visitor("[MVP+] CoolGuy123 is visiting your island!"),
            Some("CoolGuy123".to_string())
        );
    }

    #[test]
    fn island_visitor_without_rank() {
        assert_eq!(
            parse_island_visitor("Steve is visiting your island!"),
            Some("Steve".to_string())
        );
    }

    #[test]
    fn island_visitor_ignores_unrelated_lines() {
        assert_eq!(parse_island_visitor("You are visiting Bob's island"), None);
        assert_eq!(parse_island_visitor("Someone joined the lobby"), None);
    }

    #[test]
    fn name_mention_fires_on_dms_and_direct_address() {
        // Any incoming whisper counts — someone is reaching out.
        assert_eq!(
            parse_name_mention("From [VIP] Friend: yo BafBot", "BafBot"),
            Some("From [VIP] Friend: yo BafBot".to_string())
        );
        assert_eq!(
            parse_name_mention("From Steve: anything at all", "BafBot"),
            Some("From Steve: anything at all".to_string())
        );
        // Public/guild chat: only when directly addressed.
        assert_eq!(
            parse_name_mention("Guild > [MVP+] Steve: BafBot help please", "BafBot"),
            Some("Guild > [MVP+] Steve: BafBot help please".to_string())
        );
        assert_eq!(
            parse_name_mention("Party > Steve: @BafBot come here", "BafBot"),
            Some("Party > Steve: @BafBot come here".to_string())
        );
    }

    #[test]
    fn name_mention_ignores_midsentence_and_noise() {
        // Name mid-sentence in public/guild chat is NOT a mention.
        assert_eq!(
            parse_name_mention("Guild > [MVP+] Steve: i think BafBot is afk", "BafBot"),
            None
        );
        assert_eq!(
            parse_name_mention("[MVP+] Steve: lol BafBot", "BafBot"),
            None
        );
        // Bot's own guild message must not ping.
        assert_eq!(
            parse_name_mention("Guild > [MVP+] BafBot: BafBot online", "BafBot"),
            None
        );
        // Outgoing DM ("To ...") must not ping even if it contains the name.
        assert_eq!(
            parse_name_mention("To [VIP] Friend: this is BafBot", "BafBot"),
            None
        );
        // System line without a valid player sender must not ping.
        assert_eq!(
            parse_name_mention("Reward: BafBot got 5 coins", "BafBot"),
            None
        );
    }

    #[test]
    fn direct_address_only_at_start_or_at_handle() {
        assert!(is_direct_address("BafBot help", "BafBot"));
        assert!(is_direct_address("  BafBot, come here", "bafbot")); // leading space + case
        assert!(is_direct_address("yo @BafBot please", "BafBot"));
        assert!(!is_direct_address("i think BafBot is afk", "BafBot")); // mid-sentence
        assert!(!is_direct_address("BafBotter is cool", "BafBot")); // not a whole token
    }

    #[test]
    fn detects_temporary_ban_disconnect() {
        assert!(is_ban_disconnect(
            "You are temporarily banned for 29d from this server!"
        ));
    }

    #[test]
    fn detects_ban_id_disconnect() {
        assert!(is_ban_disconnect("Disconnect reason ... Ban ID: #692672FA"));
    }

    #[test]
    fn detects_permanent_ban_disconnect() {
        assert!(is_ban_disconnect(
            "You are permanently banned from this server!"
        ));
    }

    #[test]
    fn ignores_non_ban_disconnect() {
        assert!(!is_ban_disconnect("Disconnected: Timed out"));
    }

    #[test]
    fn detects_security_ban_disconnect() {
        assert!(is_ban_disconnect("Your account has been blocked."));
        assert!(is_ban_disconnect(
            "Find out more: https://www.hypixel.net/security-block"
        ));
        assert!(is_ban_disconnect("Block ID: #ABC123"));
    }

    #[test]
    fn floor_prices_come_from_a_single_bought_copy() {
        use frikadellen_baf::listing_guard::HeldItem;
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        use std::time::Instant;
        let frikadellen_baf::types::CommandType::PurchaseAuction { flip } = test_buy() else {
            unreachable!()
        };
        let entry = |name: &str, buy: u64| {
            let mut flip = flip.clone();
            flip.item_name = name.to_string();
            (flip, buy, Instant::now(), Instant::now())
        };
        let tracker: FlipTrackerMap = Arc::new(Mutex::new(HashMap::from([
            (
                "ring of the century".to_string(),
                entry("Ring of the Century", 800),
            ),
            ("5x omelette".to_string(), entry("5x Omelette", 500)),
        ])));
        // Coflnet's name markers still find the buy price.
        for name in [
            "Ring of the Century",
            "Ring of the Century!",
            "Ring of the Century-us",
        ] {
            assert_eq!(
                super::tracked_unit_buy(&tracker, name),
                Some((800, 1000)),
                "{name}"
            );
        }
        // A stack's price is not one item's; unknown items have none.
        assert_eq!(super::tracked_unit_buy(&tracker, "Omelette"), None);
        assert_eq!(super::tracked_unit_buy(&tracker, "Hyperion"), None);

        // "You purchased" has no marker; the offer's name can have one.
        let mut offers = HashMap::from([("ring of the century.".to_string(), {
            let (flip, _, at, _) = entry("Ring of the Century§c.", 0);
            (flip, at)
        })]);
        assert!(super::take_offer(&mut offers, "Hyperion", 800).is_none());
        assert!(super::take_offer(&mut offers, "Ring of the Century", 800).is_some());
        assert!(offers.is_empty());

        let held = |n: usize| -> Vec<HeldItem> {
            (0..n)
                .map(|i| HeldItem {
                    slot: 9 + i,
                    name: Some("§6Ring of the Century".to_string()),
                    uuid: None,
                    count: 1,
                })
                .collect()
        };
        let listed =
            r#"[{"item_name":"Ring of the Century","starting_bid":900,"status":"active"}]"#;
        let name = "Ring of the Century!";
        assert!(super::is_only_copy(&held(1), Some("[]"), name));
        assert!(!super::is_only_copy(&held(2), Some("[]"), name));
        assert!(!super::is_only_copy(&held(1), Some(listed), name));
        assert!(!super::is_only_copy(&held(1), None, name));
    }

    /// A rest break restarts the process, so the purchase baseline behind
    /// "Time to Sell" / profit / ROI has to reach the next process through disk.
    #[test]
    fn flip_tracker_survives_a_restart_with_its_sell_time() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!("baf-fliptracker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("flip_tracker.json");
        let _ = std::fs::remove_file(&path);

        let flip = frikadellen_baf::types::Flip {
            item_name: "Hyperion".to_string(),
            starting_bid: 100,
            target: 1_000,
            finder: Some("finder".to_string()),
            profit_perc: None,
            purchase_at_ms: None,
            uuid: Some("uuid-1".to_string()),
            list_at: None,
            received_at: None,
        };
        // Bought 90 minutes ago and still unsold; plus an offered-but-never-bought
        // flip, which must not be written.
        let bought_ago = Duration::from_secs(90 * 60);
        let then = Instant::now()
            .checked_sub(bought_ago)
            .expect("monotonic room");
        let mut map = HashMap::new();
        map.insert("hyperion".to_string(), (flip.clone(), 800u64, then, then));
        map.insert(
            "never bought".to_string(),
            (flip.clone(), 0u64, Instant::now(), Instant::now()),
        );
        let tracker: FlipTrackerMap = Arc::new(Mutex::new(map));

        save_flip_tracker(&path, "tester", &tracker);
        let restored = restore_flip_tracker(&path, "tester");

        assert_eq!(restored.len(), 1, "only bought flips are persisted");
        let (rflip, buy_price, purchased, _received) =
            restored.get("hyperion").expect("bought flip restored");
        assert_eq!(*buy_price, 800);
        assert_eq!(rflip.uuid.as_deref(), Some("uuid-1"));
        // The sell clock keeps running from the real purchase, not from now.
        let elapsed = purchased.elapsed().as_secs();
        assert!(
            (90 * 60 - 5..=90 * 60 + 5).contains(&elapsed),
            "restored purchase time drifted: {elapsed}s"
        );

        // Another account's flips must not leak into this one.
        assert!(restore_flip_tracker(&path, "someone-else").is_empty());

        // Anything older than an auction can possibly live is dropped.
        let stale = format!(
            r#"{{"tester":{{"old":{{"flip":{},"buy_price":5,"purchased_at":1,"received_at":1}}}}}}"#,
            serde_json::to_string(&flip).expect("flip json")
        );
        std::fs::write(&path, stale).expect("write stale");
        assert!(restore_flip_tracker(&path, "tester").is_empty());
        const { assert!(MAX_TRACKED_FLIP_AGE_SECS >= 6 * 24 * 60 * 60) };

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn periodic_auction_claim_requires_idle_and_empty_queue() {
        assert!(should_enqueue_periodic_auction_claim(BotState::Idle, true));
        assert!(!should_enqueue_periodic_auction_claim(
            BotState::ClaimingSold,
            true
        ));
        assert!(!should_enqueue_periodic_auction_claim(
            BotState::Idle,
            false
        ));
    }

    #[test]
    fn ah_flip_window_holds_listings_and_claims_but_not_buys() {
        use frikadellen_baf::types::CommandType;
        assert!(super::holds_for_ah_flip_window(&CommandType::ClaimSoldItem));
        assert!(super::holds_for_ah_flip_window(
            &CommandType::ClaimPurchasedItem
        ));
        assert!(!super::holds_for_ah_flip_window(&CommandType::SendChat {
            message: "/cofl delay".into()
        }));
        assert!(!super::holds_for_ah_flip_window(
            &CommandType::ManageOrders {
                cancel_open: false,
                target_item: None
            }
        ));
    }

    #[test]
    fn ah_pause_drops_bazaar_and_manage_orders_commands() {
        let paused = true;
        let buy = CommandType::BazaarBuyOrder {
            item_name: "Booster Cookie".into(),
            item_tag: None,
            amount: 1,
            price_per_unit: 1.0,
        };
        // BUY orders are always dropped during the AH pause, full or not.
        assert!(should_drop_bazaar_command_during_ah_pause(
            &buy, paused, false
        ));
        assert!(should_drop_bazaar_command_during_ah_pause(
            &buy, paused, true
        ));
        // Sells wait for the window to end, unless the inventory is full.
        let sell = CommandType::BazaarSellOrder {
            item_name: "Booster Cookie".into(),
            item_tag: None,
            amount: 1,
            price_per_unit: 1.0,
        };
        assert!(should_drop_bazaar_command_during_ah_pause(
            &sell, paused, false
        ));
        assert!(!should_drop_bazaar_command_during_ah_pause(
            &sell, paused, true
        ));
        assert!(!should_drop_bazaar_command_during_ah_pause(
            &CommandType::ClaimSoldItem,
            paused,
            false,
        ));
        // ManageOrders IS deferred during AH pause when inventory is NOT full —
        // it would block the AH flip purchase.
        let manage = CommandType::ManageOrders {
            cancel_open: false,
            target_item: None,
        };
        assert!(should_drop_bazaar_command_during_ah_pause(
            &manage, paused, false
        ));
        // ...but when the inventory IS full it must NOT be deferred, so the bot
        // can keep managing orders to free space and escape the deadlock.
        assert!(!should_drop_bazaar_command_during_ah_pause(
            &manage, paused, true
        ));
        // Nothing is dropped when not paused.
        assert!(!should_drop_bazaar_command_during_ah_pause(
            &manage, false, true
        ));
    }

    #[test]
    fn parse_cofl_profit_response_82m() {
        let msg =
            "According to our data TestUser made 82.7M in the last 0.05 days across 6 auctions";
        assert_eq!(parse_cofl_profit_response(msg), Some(82_700_000));
    }

    #[test]
    fn parse_cofl_profit_response_1b() {
        let msg =
            "According to our data Player123 made 1.5B in the last 2.3 days across 142 auctions";
        assert_eq!(parse_cofl_profit_response(msg), Some(1_500_000_000));
    }

    #[test]
    fn parse_cofl_profit_response_plain() {
        let msg = "According to our data SomeIGN made 500 in the last 0.01 days across 1 auctions";
        assert_eq!(parse_cofl_profit_response(msg), Some(500));
    }

    #[test]
    fn parse_cofl_profit_response_250k() {
        let msg = "According to our data IGN made 250K in the last 0.1 days across 3 auctions";
        assert_eq!(parse_cofl_profit_response(msg), Some(250_000));
    }

    #[test]
    fn parse_cofl_profit_response_no_match() {
        assert_eq!(parse_cofl_profit_response("Some random chat message"), None);
    }

    #[test]
    fn parse_short_number_values() {
        assert_eq!(parse_short_number("82.7M"), Some(82_700_000));
        assert_eq!(parse_short_number("1.5B"), Some(1_500_000_000));
        assert_eq!(parse_short_number("250K"), Some(250_000));
        assert_eq!(parse_short_number("500"), Some(500));
        assert_eq!(parse_short_number("1,500,000"), Some(1_500_000));
        assert_eq!(parse_short_number("abc"), None);
    }

    #[test]
    fn parse_bz_list_flip_detail_profit() {
        let line = "2xJungle Key: 1.05M -> 287K => -768K(1)";
        let (name, profit, count) = parse_bz_list_flip_detail(line).unwrap();
        assert_eq!(name, "Jungle Key");
        assert_eq!(profit, -768_000);
        assert_eq!(count, 1);
    }

    #[test]
    fn parse_bz_list_flip_detail_multiple_flips() {
        let line = "128xWorm Membrane: 7.16M -> 7.91M => 741K(7)";
        let (name, profit, count) = parse_bz_list_flip_detail(line).unwrap();
        assert_eq!(name, "Worm Membrane");
        assert_eq!(profit, 741_000);
        assert_eq!(count, 7);
    }

    #[test]
    fn parse_bz_list_flip_detail_no_match() {
        assert!(parse_bz_list_flip_detail("Some random text").is_none());
        assert!(parse_bz_list_flip_detail("Last Completed Bazaar Flips").is_none());
    }

    #[test]
    fn parse_cofl_bz_h_negative_profit() {
        let msg = "Total Profit: -234M";
        assert_eq!(parse_cofl_bz_h_total_profit(msg), Some(-234_000_000));
    }

    #[test]
    fn parse_cofl_bz_h_positive_profit() {
        let msg = "Total Profit: 1.5B";
        assert_eq!(parse_cofl_bz_h_total_profit(msg), Some(1_500_000_000));
    }

    #[test]
    fn parse_cofl_bz_h_in_context() {
        let msg = "Bazaar Profit History for TestUser (last 1 days)\nTotal Profit: -234M\nAverage Daily Profit: -33.5M";
        assert_eq!(parse_cofl_bz_h_total_profit(msg), Some(-234_000_000));
    }

    #[test]
    fn parse_cofl_bz_h_no_match() {
        assert_eq!(parse_cofl_bz_h_total_profit("Some random message"), None);
    }

    #[test]
    fn purchase_times_use_escrow_for_purchased_and_event_time_for_received() {
        let escrow_at_ms = 1_000_000;
        let event_now_ms = 1_000_055;
        let received_age_ms = 10_000;
        let (received_at_ms, purchased_at_ms) =
            super::resolve_purchase_times(event_now_ms, received_age_ms, Some(escrow_at_ms));
        assert_eq!(purchased_at_ms, escrow_at_ms);
        assert_eq!(received_at_ms, event_now_ms - received_age_ms as i64);

        // No escrow timestamp (unexpected chat ordering) falls back to event time.
        assert_eq!(
            super::resolve_purchase_times(event_now_ms, received_age_ms, None).1,
            event_now_ms
        );
    }
}

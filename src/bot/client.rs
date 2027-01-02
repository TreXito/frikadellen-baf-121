use super::bed_skip_clock::{self, Reading};
use anyhow::{anyhow, Result};
use azalea::app::PluginGroup;
use azalea::prelude::*;
use azalea_client::client_chat::ChatPacket;
use azalea_client::connection::{GamePacketHook, RawConnection};
use azalea_client::inventory::{MenuOpenedEvent, SetContainerContentEvent};
use azalea_inventory::operations::ClickType;
use azalea_protocol::packets::game::{
    c_set_display_objective::DisplaySlot, c_set_player_team::Method as TeamMethod,
    s_chat_command::ServerboundChatCommand, s_container_close::ServerboundContainerClose,
    s_sign_update::ServerboundSignUpdate, ClientboundGamePacket,
};
use azalea_protocol::packets::ConnectionProtocol;
use bevy_app::AppExit;
use once_cell::sync::Lazy;
use parking_lot::RwLock;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use super::handlers::BotEventHandlers;
use super::sign_text;
use super::vanilla_stack;
use crate::state::CommandQueue;
use crate::types::{BotState, QueuedCommand};
use crate::websocket::CoflWebSocket;

/// Scoreboard scores shared between BotClient and BotClientState:
/// objective_name -> (owner -> (display_text, score))
type ScoreboardScores = Arc<RwLock<HashMap<String, HashMap<String, (String, u32)>>>>;
/// Team data for scoreboard rendering: team_name -> (prefix, suffix, members)
type ScoreboardTeams = Arc<RwLock<HashMap<String, (String, String, Vec<String>)>>>;
/// Context of the bazaar order currently being managed by the startup workflow:
/// (is_buy_order, item_tag, order_identity, filled_amount)
type ManagingOrderContext =
    Arc<RwLock<Option<(bool, String, Option<(bool, String)>, Option<u64>)>>>;
/// Pending purchase context: `(auction_uuid, expected item name, queued_at)`.
type PendingPurchaseEntry = (String, Option<String>, std::time::Instant);
type PendingPurchaseQueue = Arc<RwLock<VecDeque<PendingPurchaseEntry>>>;

/// Connection wait duration (seconds) - time to wait for bot connection to establish
const CONNECTION_WAIT_SECONDS: u64 = 2;

/// Delay after spawning in lobby before sending /play sb command
const LOBBY_COMMAND_DELAY_SECS: u64 = 3;

/// Delay after detecting SkyBlock join before teleporting to island
const ISLAND_TELEPORT_DELAY_SECS: u64 = 2;

/// Wait time for island teleport to complete
const TELEPORT_COMPLETION_WAIT_SECS: u64 = 3;

/// How long to wait for the `/visit` GUI to open before giving up on it.
const VISIT_GUI_OPEN_WAIT_MS: u64 = 3000;
/// How long to wait after the visit GUI opens for its slots to populate.
const VISIT_GUI_CONTENT_WAIT_MS: u64 = 1500;
/// Poll interval while waiting for the visit GUI / its slots.
const VISIT_GUI_POLL_MS: u64 = 100;

/// Locate the clickable "Visit player island" entry in the `/visit` GUI by
/// name/lore instead of trusting a fixed slot. The ender-eye used to sit at
/// slot 11, but a friend with a co-op profile or multiple islands can shift
/// the entries; clicking a stale slot left the bot in the Hub and the island
/// guard bounced it through `/lobby` → `/play sb` forever.
fn visit_island_slot_from_slots(slots: &[azalea_inventory::ItemStack]) -> Option<usize> {
    if let Some(i) = find_slot_by_name(slots, "Visit player island") {
        return Some(i);
    }
    for (i, item) in slots.iter().enumerate() {
        if let Some(display) = get_item_display_name_from_slot(item) {
            let lower = remove_mc_colors(&display).to_lowercase();
            if lower.starts_with("visit ") && lower.contains("island") {
                return Some(i);
            }
        }
    }
    find_slot_by_lore_contains(slots, "visit player island")
        .or_else(|| find_slot_by_lore_contains(slots, "visit this island"))
        .or_else(|| find_slot_by_lore_contains(slots, "visit their island"))
}

/// Send the bot to its "home" island. When `visitfriend` is active this is the
/// configured friend's island — `/visit <friend>` then a click on the
/// "Visit player island" ender-eye.
/// Otherwise it is the bot's own island via `/is`. Returns once the navigation
/// input has been sent; the caller waits for the teleport to complete. A friend
/// that refuses the visit answers the click with a chat line that `main.rs`
/// turns into a session fallback to `/is` (see `crate::visitfriend`).
async fn go_to_island(bot: &Client, last_window_id: &Arc<RwLock<u8>>) {
    match crate::visitfriend::active_friend() {
        Some(friend) => {
            info!("[VisitFriend] Heading to {}'s island via /visit", friend);
            crate::visitfriend::note_attempt();
            // Clear the window id first so a slow/failed `/visit` (no GUI) is
            // detected reliably below instead of clicking into a stale window.
            *last_window_id.write() = 0;
            send_chat_command(bot, &format!("/visit {}", friend));

            // Wait for the visit GUI to open. A fixed 1.5 s sleep was too short
            // on laggy / proxied links: it saw no window, sent /is, and the
            // friend visit never happened.
            let open_deadline = tokio::time::Instant::now()
                + tokio::time::Duration::from_millis(VISIT_GUI_OPEN_WAIT_MS);
            let wid = loop {
                if crate::visitfriend::active_friend().is_none() {
                    return; // Chat refusal already queued /is.
                }
                let wid = *last_window_id.read();
                if wid != 0 {
                    break wid;
                }
                if tokio::time::Instant::now() >= open_deadline {
                    warn!("[VisitFriend] Visit GUI never opened, using /is this session");
                    crate::visitfriend::disable_for_session();
                    send_chat_command(bot, "/is");
                    return;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(VISIT_GUI_POLL_MS)).await;
            };

            // ContainerSetContent can arrive a tick after OpenScreen.
            let content_deadline = tokio::time::Instant::now()
                + tokio::time::Duration::from_millis(VISIT_GUI_CONTENT_WAIT_MS);
            let slot = loop {
                if crate::visitfriend::active_friend().is_none() {
                    return;
                }
                if *last_window_id.read() != wid || open_menu_id(bot) != Some(i32::from(wid)) {
                    warn!("[VisitFriend] Visit GUI closed before click");
                    return;
                }
                if let Ok(menu) = bot.menu() {
                    let end = *menu.player_slots_range().start();
                    if let Some(found) = visit_island_slot_from_slots(&menu.slots()[..end]) {
                        break found as i16;
                    }
                }
                if tokio::time::Instant::now() >= content_deadline {
                    warn!("[VisitFriend] No island entry, using /is this session");
                    crate::visitfriend::disable_for_session();
                    send_chat_command(bot, "/is");
                    return;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(VISIT_GUI_POLL_MS)).await;
            };
            info!("[VisitFriend] Clicking visit entry at slot {}", slot);
            click_window_slot(bot, last_window_id, wid, slot).await;
        }
        None => {
            send_chat_command(bot, "/is");
        }
    }
}

/// Timeout for waiting for SkyBlock join confirmation (seconds).
///
/// Generous on purpose: this deadline is now enforced by a real timer (it used
/// to be evaluated only when a chat message happened to arrive, so a quiet
/// link never hit it at all), and on a proxied / high-latency connection the
/// lobby → SkyBlock switch legitimately takes tens of seconds. The join chat
/// message still completes the flow as soon as it arrives; this is only the
/// no-message safety net.
const SKYBLOCK_JOIN_TIMEOUT_SECS: u64 = 45;

/// Delay before clicking accept button in trade response window (milliseconds)
/// TypeScript waits to check for "Deal!" or "Warning!" messages before accepting
const TRADE_RESPONSE_DELAY_MS: u64 = 3400;
const STARTUP_ENTRY_TIMEOUT_SECS: u64 = 60;
/// Ceiling on how long to wait for Hypixel to close the Confirm Purchase window
/// after the one confirm click (milliseconds). Measured 2026-11-13 on 96 buys:
/// the server closes it 45-114 ms after it opens (p50 60 ms), so this only
/// matters for a stuck window.
const CONFIRM_PURCHASE_SETTLE_MS: u64 = 1500;
/// When a skip pre-click went out and the Confirm Purchase window is still open
/// this long after it opened, the pre-click was dropped and the handler sends
/// its one reactive click. Kept well above the slowest measured server close
/// (114 ms) so a pre-click that landed is never doubled.
const CONFIRM_PRECLICK_MISS_MS: u64 = 250;
/// Poll interval while waiting for the server to close the confirm window.
const CONFIRM_POLL_MS: u64 = 5;

/// Whether the Confirm Purchase handler should send its one reactive click
/// after a skip pre-click. A window that is still open past the miss deadline
/// is not proof the pre-click was dropped: on 2026-11-15 20:12:01 a 60M buy got
/// "Putting coins in escrow..." 55 ms after the view opened, Hypixel kept the
/// confirm window open past 250 ms, and the reactive click ran a second escrow
/// on the same auction ("You don't have enough coins to afford this bid!").
/// The escrow message is the proof the pre-click landed.
fn reactive_confirm_due(already_sent: bool, escrow_seen: bool, past_miss_deadline: bool) -> bool {
    !already_sent && !escrow_seen && past_miss_deadline
}

/// The container id Hypixel will give the next window. Hypixel numbers
/// containers 1..=100 and wraps 100 -> 1 (measured on 79 bot logs, 37 of 37
/// wraps), so predicting `id + 1` up to 255 sends a click for container 101,
/// which never exists.
fn next_container_id(window_id: u8) -> u8 {
    if window_id >= 100 {
        1
    } else {
        window_id + 1
    }
}

/// Bed skip sends its Buy + Confirm pair this long after COFL's `purchaseAt`,
/// by the local clock, so the pair reaches Hypixel after the grace period has
/// ended.
///
/// The Confirm half goes to the window the Buy click is expected to open, so it
/// is only safe on a Buy click Hypixel accepts. On 16 timed bed buys
/// (juvenile-linux, 2026-11-11..14) the auction lifted ~5 ms after
/// `purchaseAt`. Leaving 15 ms after it, plus the one-way trip, keeps ~10 ms for
/// clock error. That costs the first tick only when a server tick falls between
/// the lift and the pair's arrival (~25% at a 5 ms RTT); the Buy-only bed
/// clicks before the pair still take that tick, and the pair's Confirm still
/// beats the reactive one. Aiming earlier would bracket the lift instead, and
/// every pair that lands before it would put a click into a window that never
/// opens, the click class behind the 2026-12-01 Watchdog ban.
const BED_SKIP_AFTER_PURCHASE_AT_MS: u64 = 15;
/// How far `purchaseAt` may disagree with the bed's own "M:SS" countdown before
/// bed skip stops trusting it with a Confirm pre-click. The countdown is whole
/// seconds, so this only catches a timestamp or a system clock that is off by
/// more than a second; the margin above covers the milliseconds.
const BED_SKIP_COUNTDOWN_TOLERANCE_MS: u64 = 1500;
/// Round trip assumed for the settle wait before any ping has been measured.
const BED_SKIP_DEFAULT_RTT_MS: u64 = 150;
/// Farthest ahead a `purchaseAt` can aim a pair: the bed loop gives up 70 s
/// after it starts, so a pair planned later would never go out.
const BED_SKIP_MAX_AHEAD_MS: u64 = 70_000;

/// Set when a bed skip pair reached Hypixel before the bed lifted, so its
/// Confirm went to a window that never opened. Bed skip then stays off until it
/// is turned back on by hand: once is a mistimed `purchaseAt` or clock, twice is
/// a pattern, and every one of those clicks is the kind that preceded the
/// 2026-12-01 Watchdog ban. `trip_bed_skip` also writes `bed_skip = false` to
/// config.toml, because the bot re-execs itself on every rest break, account
/// switch and stall, and a static would come back false each time.
static BED_SKIP_TRIPPED: AtomicBool = AtomicBool::new(false);
/// A bed skip pair's Buy and Confirm went out for the current purchase. Holds
/// the instant the pair was sent; taken by the Confirm Purchase handler, and
/// cleared at purchase start.
static BED_SKIP_PAIR: parking_lot::Mutex<Option<tokio::time::Instant>> =
    parking_lot::const_mutex(None);
/// How many Buy clicks the bed loop had sent for the current purchase when bed
/// skip's pair went out (0 = no pair out). A grace-period reply to the Nth Buy
/// click counts from 1, so this is the reply count at which at least one reply
/// came from the pair's Buy or a later one: the pair arrived during the grace
/// period.
static BED_SKIP_PAIR_BUY_NTH: AtomicU32 = AtomicU32::new(0);
/// "This BIN sale is still in its grace period!" replies seen for the current
/// purchase. Hypixel sends one per Buy click it refuses during the grace
/// period; counting under-reports if it drops or merges any, never over-reports.
static BED_SKIP_GRACE_REPLIES: AtomicU32 = AtomicU32::new(0);

/// Turn bed skip off, once, say why, and write `bed_skip = false` so the setting
/// survives the bot re-execing itself.
fn trip_bed_skip(state: &BotClientState, why: &str) {
    if BED_SKIP_TRIPPED.swap(true, Ordering::Relaxed) {
        return;
    }
    // The trip static does not survive `restart_process` (rest breaks, account
    // switches, stalls), config.toml does. Off the poll loop: this runs from the
    // bed loop and from the packet handler.
    tokio::task::spawn_blocking(|| {
        if let Err(e) =
            crate::config::ConfigLoader::new().update_property(|config| config.bed_skip = false)
        {
            warn!("[AH] Bed skip: could not write bed_skip = false to config.toml: {e}");
        }
    });
    warn!(
        "[AH] Bed skip: {}. Bed skip is off until you turn it back on (bed_skip = false written to config.toml): check purchaseAt and the system clock (NTP)",
        why
    );
    let _ = state.event_tx.send(BotEvent::ChatMessage(
        "\u{00A7}f[\u{00A7}4BAF\u{00A7}f]: \u{00A7}cBed skip paused after a suspected timing miss. Check the logs and chronyc tracking before re-enabling.".to_string(),
    ));
}

/// The pair's own settle window, from the instant it was sent: long enough for
/// an accepted pair to open Confirm Purchase, be handled, and have its escrow
/// message arrive, so a late window is not taken for a refused Buy. Two round
/// trips plus a second is deliberately generous: the check it feeds turns bed
/// skip off until it is turned back on by hand, so it fires on a bed that is
/// really still up, not on a slow server.
fn bed_skip_settle_after_send(sent_at: tokio::time::Instant) -> tokio::time::Instant {
    let rtt_ms = crate::hypixel_ping::latest_live_ping_ms()
        .unwrap_or(BED_SKIP_DEFAULT_RTT_MS)
        .max(BED_SKIP_DEFAULT_RTT_MS);
    sent_at + tokio::time::Duration::from_millis(bed_skip_settle_ms(rtt_ms))
}

/// Last instant a bed skip pair's Confirm can still land, from the instant the
/// pair was sent. The Confirm rides in the same flush as the pair's Buy and
/// names the window that Buy opens, so it is applied with that Buy or not at
/// all: one trip covers it, plus the miss margin the nugget rule already
/// allows. When an earlier Buy-only bed click opened the window instead, the
/// pair's Buy is refused and its Confirm lands on that open window, which is
/// the case this waits for.
///
/// Deliberately not [`bed_skip_settle_after_send`]: that window is generous
/// because it feeds a trip that turns the feature off, and reusing it would
/// make the one recovery click an accepted bed needs arrive a second late.
fn bed_skip_pair_confirm_due(sent_at: tokio::time::Instant) -> tokio::time::Instant {
    let rtt_ms = crate::hypixel_ping::latest_live_ping_ms()
        .unwrap_or(BED_SKIP_DEFAULT_RTT_MS)
        .max(BED_SKIP_DEFAULT_RTT_MS);
    sent_at + tokio::time::Duration::from_millis(rtt_ms.saturating_add(CONFIRM_PRECLICK_MISS_MS))
}

/// When the Confirm Purchase handler may send its reactive click if the pair's
/// Confirm never landed. Normally that is [`CONFIRM_PRECLICK_MISS_MS`] after the
/// window opened. When a bed skip pair is out, it can still be in flight: an
/// earlier Buy-only bed click may have opened this window, and the pair's
/// Confirm then lands one trip after the pair was sent
/// ([`bed_skip_pair_confirm_due`]).
fn confirm_miss_at(
    opened_at: tokio::time::Instant,
    pair_due_at: Option<tokio::time::Instant>,
) -> tokio::time::Instant {
    let base = opened_at + tokio::time::Duration::from_millis(CONFIRM_PRECLICK_MISS_MS);
    match pair_due_at {
        Some(due_at) => base.max(due_at),
        None => base,
    }
}

/// Start of a purchase: no pre-click is out yet, and nothing carries over from
/// the last one. A pair whose Confirm the handler never took belongs to a view
/// that closed without a purchase; say so, since its Confirm went to a window
/// that never opened.
fn reset_bed_skip_before_purchase() {
    if BED_SKIP_PAIR.lock().take().is_some() {
        info!(
            "[AH] Bed skip: the last pair's Confirm never reached a Confirm Purchase window (that view closed without a buy)"
        );
    }
    BED_SKIP_PAIR_BUY_NTH.store(0, Ordering::Relaxed);
    BED_SKIP_GRACE_REPLIES.store(0, Ordering::Relaxed);
}

/// Milliseconds from now until bed skip sends its pair, given how far away
/// `purchaseAt` is. `None` when `purchaseAt` is not in the future (a bed still
/// showing after it means this clock or the timestamp is off) or is beyond
/// [`BED_SKIP_MAX_AHEAD_MS`].
fn bed_skip_send_in_ms(purchase_at_in_ms: i64) -> Option<u64> {
    u64::try_from(purchase_at_in_ms)
        .ok()
        .filter(|&ms| ms > 0 && ms <= BED_SKIP_MAX_AHEAD_MS)
        .map(|ms| ms + BED_SKIP_AFTER_PURCHASE_AT_MS)
}

/// Whether `purchaseAt` agrees with the countdown the bed item shows. A bed
/// without a readable countdown does not veto.
fn purchase_at_matches_countdown(purchase_at_in_ms: u64, countdown_secs: Option<u64>) -> bool {
    countdown_secs.is_none_or(|secs| {
        purchase_at_in_ms.abs_diff(secs.saturating_mul(1000)) <= BED_SKIP_COUNTDOWN_TOLERANCE_MS
    })
}

/// How long after the pair a bed that is still up proves the pair came too
/// early. An accepted pair replaces the view one round trip later, plus a server
/// tick; this waits two of them plus a second, so neither a lag spike nor a slow
/// Confirm Purchase is taken for a miss. Waiting costs nothing: Buy-only bed
/// clicks go on meanwhile. See [`bed_skip_settle_after_send`]; the Confirm
/// Purchase handler uses the tighter [`bed_skip_pair_confirm_due`], so a pair
/// that really missed still gets its recovery click on the nugget rule's
/// timescale.
fn bed_skip_settle_ms(rtt_ms: u64) -> u64 {
    rtt_ms.saturating_mul(2).saturating_add(1_000)
}

/// When bed skip sends the Buy + Confirm pair for one timed bed.
#[derive(Debug, Clone, Copy)]
struct BedSkipPlan {
    planned_at: Reading,
    target: std::time::SystemTime,
    send_at: tokio::time::Instant,
}

/// A pair whose Confirm went out, waiting to see whether Hypixel took it.
#[derive(Debug, Clone, Copy)]
struct BedSkipSent {
    settle_until: tokio::time::Instant,
    confirm_window: u8,
}

/// Plan bed skip's pair for the bed in slot 31 of the open view. `None` means
/// Buy-only bed clicks, exactly as without bed skip.
fn plan_bed_skip(
    bot: &Client,
    purchase_at_in_ms: Option<i64>,
    planned_at: Reading,
) -> Option<BedSkipPlan> {
    use azalea::entity::inventory::Inventory;

    if BED_SKIP_TRIPPED.load(Ordering::Relaxed) {
        info!("[AH] Bed skip: off until restart after an early pair, Buy clicks only");
        return None;
    }
    if !planned_at.verified(bed_skip_clock::sample()) {
        return None;
    }
    let Some(diff) = purchase_at_in_ms else {
        info!("[AH] Bed skip: no purchaseAt for this bed, Buy clicks only");
        return None;
    };
    let Some(send_in_ms) = bed_skip_send_in_ms(diff) else {
        if diff <= 0 {
            warn!(
                "[AH] Bed skip: bed still up {}ms after purchaseAt, not trusting it with a Confirm pre-click",
                diff.unsigned_abs()
            );
        } else {
            warn!(
                "[AH] Bed skip: purchaseAt is {}ms away, past the bed wait, Buy clicks only",
                diff
            );
        }
        return None;
    };
    let countdown_secs = bot.component::<Inventory>().ok().and_then(|inv| {
        inv.menu()
            .slots()
            .get(31)
            .and_then(parse_bed_remaining_secs)
    });
    if !purchase_at_matches_countdown(diff as u64, countdown_secs) {
        warn!(
            "[AH] Bed skip: purchaseAt is {}ms away but the bed shows {}s, not trusting it with a Confirm pre-click",
            diff,
            countdown_secs.unwrap_or_default()
        );
        return None;
    }
    info!(
        "[AH] Bed skip: Buy + Confirm pair in {}ms ({}ms after purchaseAt)",
        send_in_ms, BED_SKIP_AFTER_PURCHASE_AT_MS
    );
    let delay = tokio::time::Duration::from_millis(send_in_ms);
    Some(BedSkipPlan {
        planned_at,
        target: planned_at.wall + delay,
        send_at: planned_at.monotonic + delay,
    })
}

enum PairOutcome {
    ViewChanged,
    ClockRejected,
    Attempted { buy_sent: bool, confirm_sent: bool },
}

impl BedSkipPlan {
    fn allows_pair(self, now: Reading, sample: Option<Reading>, tripped: bool) -> bool {
        !tripped
            && now.verified(sample)
            && now.consistent_with(self.planned_at)
            && now.monotonic >= self.send_at
            && now.wall >= self.target
    }
}

fn send_bed_skip_pair(
    bot: &Client,
    state: &BotClientState,
    window_id: u8,
    plan: BedSkipPlan,
) -> PairOutcome {
    use azalea::entity::inventory::Inventory;

    let confirm_window = next_container_id(window_id);
    let (buy, confirm) = {
        let mut ecs = bot.ecs.write();
        if ecs.get::<Inventory>(bot.entity).map(|inv| inv.id) != Some(window_id as i32) {
            return PairOutcome::ViewChanged;
        }
        let sample = bed_skip_clock::sample();
        if !plan.allows_pair(
            Reading::now(),
            sample,
            BED_SKIP_TRIPPED.load(Ordering::Acquire),
        ) {
            return PairOutcome::ClockRejected;
        }
        let buy = write_click(&mut ecs, bot.entity, window_id, 31);
        let confirm = buy
            .is_ok()
            .then(|| write_click(&mut ecs, bot.entity, confirm_window, 11));
        if matches!(confirm, Some(Ok(_))) {
            state.skip_click_sent.store(true, Ordering::Release);
            *BED_SKIP_PAIR.lock() = Some(tokio::time::Instant::now());
        }
        (buy, confirm)
    };
    let buy_sent = report_click(window_id, 31, buy);
    let confirm_sent = confirm.is_some_and(|c| report_click(confirm_window, 11, c));
    PairOutcome::Attempted {
        buy_sent,
        confirm_sent,
    }
}

/// How long a hand-sent `/viewauction` arms the Idle auto-buy. Hypixel opens
/// the view within one round trip, so a few seconds covers any lag spike.
const MANUAL_VIEWAUCTION_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether a chat command opens an auction view by hand (`/viewauction <uuid>`).
fn is_viewauction_command(message: &str) -> bool {
    message
        .trim_start()
        .get(..13)
        .is_some_and(|head| head.eq_ignore_ascii_case("/viewauction "))
}

/// Whether a BIN Auction View that opened while Idle was asked for by hand:
/// a `/viewauction` went out within [`MANUAL_VIEWAUCTION_TTL`] of `now`.
fn manual_viewauction_armed(armed_at: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    armed_at.is_some_and(|t| now.saturating_duration_since(t) <= MANUAL_VIEWAUCTION_TTL)
}

/// Brief delay after closing a stale window so Hypixel processes the
/// container-close packet before the next command is sent.
const WINDOW_CLOSE_DELAY_MS: u64 = 150;
const MAX_CLAIM_SOLD_UUID_QUEUE: usize = 64;
/// Delay before retrying the auction flow after closing a window to remove a
/// stuck item from the auction slot.  Gives Hypixel time to process the
/// container-close packet and return the item to inventory.
const AUCTION_RETRY_AFTER_STUCK_ITEM_MS: u64 = 2000;
/// Maximum number of retry attempts when "You already have an item in the auction
/// slot!" keeps recurring.  After this many retries the bot gives up and goes Idle
/// instead of looping indefinitely and risking a "Sending packets too fast!" kick.
const MAX_AUCTION_STUCK_ITEM_RETRIES: u8 = 3;
/// When `auction_slot_blocked` is set after exhausting stuck-item retries,
/// this flag prevents further SellToAuction attempts until it is cleared
/// (e.g. by a successful ClaimSold cycle that frees the slot).
/// Cleared by the ClaimingSold → Idle transition or ManageOrders completion.
/// Fallback slot index for "Manage Orders" in the Bazaar GUI when dynamic name
/// lookup fails.  Hypixel's default layout places it at slot 50.
const MANAGE_ORDERS_FALLBACK_SLOT: usize = 50;
/// Fallback slot index for "Sell Inventory Now" in the Bazaar GUI when dynamic
/// name lookup fails.  Hypixel's default layout places it at slot 47.
const SELL_INVENTORY_NOW_FALLBACK_SLOT: usize = 47;
/// Debounce interval for `rebuild_cached_window_json` on `ContainerSetSlot` events.
/// Individual slot updates are coalesced within this window to avoid excessive CPU
/// from repeated NBT extraction + JSON serialisation during rapid GUI interactions.
const WINDOW_CACHE_REBUILD_DEBOUNCE_MS: u64 = 100;
/// Debounce interval for `rebuild_cached_inventory_json` on `ContainerSetSlot` events.
/// Same rationale as `WINDOW_CACHE_REBUILD_DEBOUNCE_MS`: coalesces rapid per-slot
/// updates into a single rebuild to keep the ECS World lock acquisition frequency low
/// and reduce CPU spent on repeated JSON serialisation.
const INVENTORY_CACHE_REBUILD_DEBOUNCE_MS: u64 = 100;
/// Timeout (seconds) for `wait_for_collect_confirmation` and
/// `wait_for_cancel_confirmation` to consider an action unprocessed.
/// Raised from 5 → 8 to accommodate Hypixel server lag that caused
/// frequent false "not confirmed" warnings and skipped events.
const ORDER_ACTION_CONFIRMATION_TIMEOUT_SECS: u64 = 8;
/// Maximum number of cancel attempts per order before giving up.
/// After this many failed cancel clicks in Order options, the order is skipped
/// so the bot doesn't get stuck retrying indefinitely.
const MAX_CANCEL_RETRIES: u32 = 5;
/// Minimum number of empty player-inventory slots required to consider the
/// inventory "not full".  Used when verifying the `inventory_full` flag
/// against actual slot counts so stale flags are auto-cleared after a manual
/// instasell or any other action that frees space.
const MIN_FREE_SLOTS_FOR_BUY: u8 = 2;
/// Threshold for "near full" inventory — when the number of empty slots is
/// at or below this value, the bot stops claiming purchased items (bids) to
/// keep space available for selling.
const NEAR_FULL_SLOT_THRESHOLD: u8 = 4;
/// Hypixel sends this as soon as the SkyBlock profile is active. Matching it
/// starts the cookie/startup workflow without waiting for the generic timeout.
static SKYBLOCK_PROFILE_STATUS_RE: Lazy<regex::Regex> = Lazy::new(|| {
    regex::Regex::new(r"(?i)^\s*you are playing on profile:\s*.+$")
        .expect("valid SkyBlock profile-status regex")
});
#[cfg(test)]
static SOLD_FOR_PRICE_RE: Lazy<regex::Regex> = Lazy::new(|| {
    regex::Regex::new(r"(?i)sold\s*for[: ]+\s*([0-9,]+)\s*coins").expect("valid sold-for regex")
});
#[cfg(test)]
static SOLD_BUYER_RE: Lazy<regex::Regex> =
    Lazy::new(|| regex::Regex::new(r"(?i)buyer[: ]+\s*([^\n]+)").expect("valid sold-buyer regex"));

fn is_skyblock_join_message(clean_message: &str) -> bool {
    clean_message.starts_with("Welcome to Hypixel SkyBlock")
        || SKYBLOCK_PROFILE_STATUS_RE.is_match(clean_message)
        || (clean_message.starts_with("[Profile]") && clean_message.contains("currently"))
        || (clean_message.starts_with("[") && {
            let upper = clean_message.to_uppercase();
            upper.contains("SKYBLOCK") && upper.contains("PROFILE")
        })
}

/// Atomically claim the lobby → SkyBlock → island transition. Returns true for
/// exactly one caller across the chat-detection, join-timeout and watchdog
/// paths so `run_startup_workflow` can never fire twice (two concurrent runs
/// would double-send `/sbmenu` and `/ah` and burn both 60s queue slots).
fn claim_startup_transition(state: &BotClientState) -> bool {
    let mut teleported = state.teleported_to_island.write();
    if *teleported {
        return false;
    }
    *teleported = true;
    *state.joined_skyblock.write() = true;
    true
}

/// Shared tail of every startup path: wait out the island teleport, then run
/// the startup workflow.
fn spawn_startup_after_teleport(bot: Client, state: &BotClientState) {
    let bot_state = state.bot_state.clone();
    let event_tx_startup = state.event_tx.clone();
    let manage_orders_cancelled_startup = state.manage_orders_cancelled.clone();
    let auto_cookie_startup = state.auto_cookie_hours.clone();
    let command_queue_startup = state.command_queue.clone();
    let startup_in_progress_startup = state.startup_in_progress.clone();
    let enable_bazaar_flips_startup = state.enable_bazaar_flips.clone();
    let last_window_id_startup = state.last_window_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(tokio::time::Duration::from_secs(ISLAND_TELEPORT_DELAY_SECS)).await;
        // Go home: friend's island via /visit + island entry when
        // visitfriend is active, else /is.
        go_to_island(&bot, &last_window_id_startup).await;
        tokio::time::sleep(tokio::time::Duration::from_secs(
            TELEPORT_COMPLETION_WAIT_SECS,
        ))
        .await;
        run_startup_workflow(
            bot,
            bot_state,
            event_tx_startup,
            manage_orders_cancelled_startup,
            auto_cookie_startup,
            command_queue_startup,
            startup_in_progress_startup,
            enable_bazaar_flips_startup,
        )
        .await;
    });
}

// ---------------------------------------------------------------------------
// Bevy Plugin: PacketAcceleratorPlugin
//
// Registers ECS observers for MenuOpenedEvent and SetContainerContentEvent
// that fire DURING the ECS frame (in apply_deferred, between PreUpdate and
// Update).  This is significantly earlier than the Event::Packet pipeline
// which only delivers events AFTER the frame completes:
//
//   Event::Packet path:
//     PreUpdate (read_packets) → Update (packet_listener) → channel →
//     event_copying_task → dispatch loop → spawn handler → handler runs
//
//   Observer path (this plugin):
//     PreUpdate (read_packets → process_packet → commands.trigger) →
//     apply_deferred → observer fires → Notify set
//     → After frame: waiting task resumes immediately
//
// On busy servers (many entities/chunks/events), the Event::Packet path
// can add 20-70 ms of pipeline delay on top of network RTT.  The observer
// path eliminates this overhead for time-critical purchase operations.
//
// ## Anti-Cheat Safety Analysis
//
// This plugin is safe and will NOT trigger Hypixel anti-cheat because:
//
// 1. **No new packets sent** — The plugin only fires Notify signals earlier.
//    It does NOT send any packets to the server.  The actual buy-click path
//    (click_window_slot) is completely unchanged.
//
// 2. **gold_nugget gate unchanged** — The buy-click is still gated on
//    slot 31 containing gold_nugget (see handle_window_interaction).
//    Clicking before the item loads ("impossible action") is still
//    impossible because the slot check runs before any click.
//
// 3. **Standard Minecraft protocol** — All clicks use normal
//    ServerboundContainerClick packets with correct window IDs, slot
//    numbers, and state IDs.  No packet modification or forging.
//
// 4. **TCP ordering guarantees safety** — The server sends OpenScreen →
//    client detects it → client clicks.  Because TCP preserves order,
//    the server will always have finished sending the window before it
//    receives the client's click response.  Faster client-side detection
//    cannot produce out-of-order packets.
//
// 5. **Timing within normal variance** — The 20-70ms improvement is well
//    within normal network latency variance.  A player with 30ms ping
//    naturally has 70ms lower latency than one with 100ms ping.
//    The accelerator just removes internal pipeline overhead so the bot
//    performs as its network latency allows, same as any other client.
//
// 6. **Pre-existing behavior** — The fast account (same server, different
//    bot instance) already operates at the accelerated speed (~58ms).
//    This plugin brings the slow path (~128ms) to parity by eliminating
//    Azalea's internal Event::Packet channel overhead.
// ---------------------------------------------------------------------------

/// Information about the most recently opened window, set by the ECS observer.
#[derive(Clone, Debug)]
pub struct WindowOpenInfo {
    pub window_id: i32,
    pub title: String,
    pub timestamp: std::time::Instant,
}

/// Shared bridge between the Bevy ECS observers and async tokio tasks.
/// The ECS observers write data here; the purchase handler reads it.
#[derive(Clone, bevy_ecs::prelude::Resource)]
struct PacketAcceleratorBridge {
    /// Fired when any window opens (MenuOpenedEvent observer).
    window_open_notify: Arc<tokio::sync::Notify>,
    /// Most recent window open info (set by MenuOpenedEvent observer).
    window_open_info: Arc<RwLock<Option<WindowOpenInfo>>>,
    /// Fired when container content is set (SetContainerContentEvent observer).
    slot_data_notify: Arc<tokio::sync::Notify>,
}

/// Bevy Plugin that registers ECS-level observers for instant packet detection,
/// and the packet hook that sends the buy click inside the frame.
pub struct PacketAcceleratorPlugin {
    bridge: PacketAcceleratorBridge,
    state: BotClientState,
}

impl PacketAcceleratorPlugin {
    fn new(state: BotClientState) -> Self {
        Self {
            bridge: PacketAcceleratorBridge {
                window_open_notify: state.window_open_notify.clone(),
                window_open_info: state.window_open_info.clone(),
                slot_data_notify: state.slot_data_notify.clone(),
            },
            state,
        }
    }
}

impl bevy_app::Plugin for PacketAcceleratorPlugin {
    fn build(&self, app: &mut bevy_app::App) {
        app.insert_resource(self.bridge.clone());
        app.add_observer(on_menu_opened);
        app.add_observer(on_container_set_content);
        let state = self.state.clone();
        app.insert_resource(GamePacketHook(Arc::new(
            move |ecs: &mut bevy_ecs::world::World,
                  entity: bevy_ecs::entity::Entity,
                  packet: &ClientboundGamePacket| {
                instant_buy_on_packet(&state, ecs, entity, packet)
            },
        )));
    }
}

/// [`BotClientState::instant_buy`]: no purchase armed.
const INSTANT_BUY_OFF: i32 = -1;
/// [`BotClientState::instant_buy`]: `/viewauction` sent, the view has not opened.
const INSTANT_BUY_AWAIT_VIEW: i32 = 0;

/// What the in-frame buy click does with one packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstantBuyStep {
    /// Not ours, or nothing decided yet.
    Ignore,
    /// The auction view opened: wait for slot 31 in this container.
    AwaitSlot(i32),
    /// Slot 31 of the view may have changed: read it.
    ReadSlot(u8),
    /// Not a BIN view we asked for, or it went away: leave it to the handlers.
    Disarm,
}

/// Decide what one packet means for an armed in-frame buy. `stage` is
/// [`BotClientState::instant_buy`]; `view_title` turns an OpenScreen title into
/// the parsed window title, and is only called for an OpenScreen.
fn instant_buy_step(
    stage: i32,
    packet: &ClientboundGamePacket,
    view_title: impl FnOnce(&azalea_chat::FormattedText) -> String,
) -> InstantBuyStep {
    if stage == INSTANT_BUY_OFF {
        return InstantBuyStep::Ignore;
    }
    match packet {
        // The first window after /viewauction decides, like the fast path.
        ClientboundGamePacket::OpenScreen(open) => {
            if stage == INSTANT_BUY_AWAIT_VIEW
                && (1..=u8::MAX as i32).contains(&open.container_id)
                && view_title(&open.title).contains("Auction View")
            {
                InstantBuyStep::AwaitSlot(open.container_id)
            } else {
                InstantBuyStep::Disarm
            }
        }
        ClientboundGamePacket::ContainerSetContent(p) if stage > 0 && p.container_id == stage => {
            InstantBuyStep::ReadSlot(stage as u8)
        }
        ClientboundGamePacket::ContainerSetSlot(p)
            if stage > 0 && p.container_id == stage && p.slot == 31 =>
        {
            InstantBuyStep::ReadSlot(stage as u8)
        }
        ClientboundGamePacket::ContainerClose(_) if stage > 0 => InstantBuyStep::Disarm,
        _ => InstantBuyStep::Ignore,
    }
}

/// Send the buy click from inside the frame that delivers the BIN view's slot 31.
///
/// Runs from azalea's [`GamePacketHook`], right after each game packet is
/// handled and with the world already updated. The tokio fast path that used to
/// do this woke on the observer's notify and then waited for the frame to
/// finish, once per ECS lock it took (menu, prediction, registries, connection):
/// 5 ms on average, 16 ms at p99, 50 ms worst. Here the click is queued on the
/// connection while the frame still runs, so it reaches the writer thread
/// within microseconds of the slot data.
///
/// Same gates as the fast path: a purchase armed it, the first window to open
/// is an "Auction View", the first item in slot 31 is a gold_nugget, and
/// `fast_buy_clicked` is claimed before any click. Anything else disarms it and
/// leaves the window to the Event::Packet handlers (bed timing, potato,
/// feather). Locks shared with tokio tasks are only tried, never waited on: a
/// task can hold one while it waits for this frame's ECS lock.
fn instant_buy_on_packet(
    state: &BotClientState,
    ecs: &mut bevy_ecs::world::World,
    entity: bevy_ecs::entity::Entity,
    packet: &ClientboundGamePacket,
) {
    let stage = state.instant_buy.load(Ordering::Acquire);
    let purchasing = || {
        state
            .bot_state
            .try_read()
            .is_some_and(|s| *s == BotState::Purchasing)
    };
    let window_id = match instant_buy_step(stage, packet, |title| {
        state.handlers.parse_window_title(&title.to_string())
    }) {
        InstantBuyStep::Ignore => return,
        InstantBuyStep::Disarm => {
            state.instant_buy.store(INSTANT_BUY_OFF, Ordering::Release);
            return;
        }
        InstantBuyStep::AwaitSlot(window_id) => {
            if !purchasing() {
                state.instant_buy.store(INSTANT_BUY_OFF, Ordering::Release);
                return;
            }
            if let Some(mut opened) = state.bin_view_open_time.try_write() {
                opened.get_or_insert_with(std::time::Instant::now);
            }
            state.instant_buy.store(window_id, Ordering::Release);
            return;
        }
        InstantBuyStep::ReadSlot(window_id) => window_id,
    };

    let slot_31 = {
        use azalea::entity::inventory::Inventory;
        let Some(inventory) = ecs.get::<Inventory>(entity) else {
            return;
        };
        if inventory.id != window_id as i32 {
            return;
        }
        match inventory.menu().slots().get(31) {
            Some(stack) if stack.is_present() => stack.kind().to_string().to_lowercase(),
            _ => return,
        }
    };

    // The first item in slot 31 decides, as on the fast path.
    state.instant_buy.store(INSTANT_BUY_OFF, Ordering::Release);
    if !slot_31.contains("gold_nugget") || !purchasing() {
        return;
    }
    if state.fast_buy_clicked.swap(true, Ordering::AcqRel) {
        return;
    }

    let buy = write_click(ecs, entity, window_id, 31);
    let confirm_window = next_container_id(window_id);
    let pre_click =
        (state.skip && buy.is_ok()).then(|| write_click(ecs, entity, confirm_window, 11));
    if buy.is_err() {
        // Let the fallback paths try: nothing went out.
        state.fast_buy_clicked.store(false, Ordering::Release);
    }
    if state.skip {
        state
            .skip_click_sent
            .store(matches!(pre_click, Some(Ok(_))), Ordering::Release);
    }

    // Logging waits until both clicks are queued.
    if let Some(t0) = state.purchase_start_time.try_read().and_then(|t| *t) {
        info!(
            "[Timing] /viewauction → in-frame buy click: {:.1}ms",
            t0.elapsed().as_secs_f64() * 1000.0
        );
    }
    report_click(window_id, 31, buy);
    if let Some(pre_click) = pre_click {
        report_click(confirm_window, 11, pre_click);
        info!(
            "[AH] In-frame skip: pre-clicked confirm slot 11 on window {} (same burst)",
            confirm_window
        );
    } else if buy.is_ok() {
        info!("[AH] In-frame: gold_nugget confirmed — buy click sent");
    }
}

/// ECS Observer: fires during apply_deferred when the server sends OpenScreen.
/// Sets the window info and notifies any waiting purchase handler task.
fn on_menu_opened(
    event: bevy_ecs::observer::On<MenuOpenedEvent>,
    bridge: bevy_ecs::system::Res<PacketAcceleratorBridge>,
) {
    let ev = event.event();
    let title = ev.title.to_string();
    let window_id = ev.window_id;
    *bridge.window_open_info.write() = Some(WindowOpenInfo {
        window_id,
        title,
        timestamp: std::time::Instant::now(),
    });
    bridge.window_open_notify.notify_waiters();
}

/// ECS Observer: fires during apply_deferred when the server sends
/// ContainerSetContent.  This is the same data that populates slot 31 in
/// the BIN Auction View.  Notifying here lets the purchase handler react
/// to slot data without waiting for the Event::Packet pipeline.
fn on_container_set_content(
    _event: bevy_ecs::observer::On<SetContainerContentEvent>,
    bridge: bevy_ecs::system::Res<PacketAcceleratorBridge>,
) {
    bridge.slot_data_notify.notify_waiters();
}

/// Main bot client wrapper for Azalea
///
/// Provides integration with Azalea 0.16 for Minecraft 26.3 on Hypixel.
///
/// ## Key Features
///
/// - Microsoft authentication (azalea::Account::microsoft)
/// - Connection to Hypixel (mc.hypixel.net)
/// - Window packet handling (open_window, container_close)
/// - Chat message filtering (Coflnet messages)
/// - Window clicking with action counter (anti-cheat)
/// - NBT parsing for SkyBlock item IDs
///
/// ## References
///
/// - Original TypeScript: `/tmp/frikadellen-baf/src/BAF.ts`
/// - Azalea examples: https://github.com/azalea-rs/azalea/tree/main/azalea/examples
#[derive(Clone)]
pub struct BotClient {
    /// Current bot state
    state: Arc<RwLock<BotState>>,
    /// Action counter for window clicks (anti-cheat)
    action_counter: Arc<RwLock<i16>>,
    /// Last window ID seen
    last_window_id: Arc<RwLock<u8>>,
    /// Event handlers
    handlers: Arc<BotEventHandlers>,
    /// Event sender channel
    event_tx: mpsc::UnboundedSender<BotEvent>,
    /// Event receiver channel (cloned for each listener)
    event_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<BotEvent>>>,
    /// Command sender channel (for sending commands to the bot)
    command_tx: mpsc::UnboundedSender<QueuedCommand>,
    /// Command receiver channel (for the event handler to receive commands)
    command_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<QueuedCommand>>>,
    /// Scoreboard scores shared with BotClientState: objective_name -> (owner -> (display_text, score))
    scoreboard_scores: ScoreboardScores,
    /// Which objective is displayed in the sidebar slot (shared with BotClientState)
    sidebar_objective: Arc<RwLock<Option<String>>>,
    /// Team data for scoreboard rendering: team_name -> (prefix, suffix, members)
    scoreboard_teams: ScoreboardTeams,
    /// Count of bazaar orders cancelled during startup order management
    manage_orders_cancelled: Arc<RwLock<u64>>,
    /// Set when "You reached your maximum of XY Bazaar orders!" is received.
    /// Cleared when an order fills (Claimed message detected).
    bazaar_at_limit: Arc<AtomicBool>,
    /// Set when "[Bazaar] You reached the daily limit" is detected.
    /// Cleared on account switch or at 0:00 UTC daily reset.
    bazaar_daily_limit: Arc<AtomicBool>,
    /// Set when "Maximum auction count reached" is detected in the Manage Auctions GUI.
    /// Cleared when an auction is sold/claimed (slot freed). Prevents repeated
    /// SellToAuction → /ah → limit-detected → idle loops.
    auction_at_limit: Arc<AtomicBool>,
    /// Set after exhausting `MAX_AUCTION_STUCK_ITEM_RETRIES` while trying to
    /// list an item — "You already have an item in the auction slot!" kept
    /// recurring.  Prevents further SellToAuction commands from being processed
    /// until a successful ClaimSold/ManageOrders cycle clears it.
    auction_slot_blocked: Arc<AtomicBool>,
    /// Retry counter for "You already have an item in the auction slot!" errors.
    /// Shared with BotClientState so clearing the blocked flag also resets retries.
    auction_stuck_item_retries: Arc<std::sync::atomic::AtomicU8>,
    /// Set when the server rejects an order placement (e.g. "Your price isn't
    /// competitive enough").  Cleared before each confirm-click so only the
    /// response to the *current* placement attempt is captured.
    bazaar_order_rejected: Arc<AtomicBool>,
    /// Cached player-inventory JSON (serialised Window object).
    /// Updated on every ContainerSetContent / ContainerSetSlot for the player
    /// inventory window (id 0) so that getInventory can be answered instantly,
    /// in parallel with any ongoing Hypixel interaction — matching TypeScript
    /// BAF.ts which calls `JSON.stringify(bot.inventory)` directly without
    /// waiting for a command-queue slot.
    cached_inventory_json: Arc<RwLock<Option<String>>>,
    /// AUTO_COOKIE config value passed through to BotClientState.
    auto_cookie_hours: Arc<RwLock<u64>>,
    /// Config gate for purchaseAt-based bed (grace-period) timing mode.
    pub bedtiming: bool,
    /// Enable skip-click: pre-click confirm on predicted Confirm Purchase window.
    pub skip: bool,
    /// Enable bed skip: send one Buy + Confirm pair just after a timed bed lifts.
    pub bed_skip: bool,
    /// Interval in milliseconds for grace-period bed/gold_nugget click loops.
    pub bed_spam_click_delay: u64,
    /// Item name to sell via bazaar "Sell Instantly" when inventory is full
    insta_sell_item: Arc<RwLock<Option<String>>>,
    /// How many ms before bed timer expiry to start pre-clicking (default: 100).
    pub bed_pre_click_ms: u64,
    /// Items the bot has listed on the AH (by lowercase item name).
    /// Used to filter out coop member sales from our own sales.
    active_auction_listings: Arc<RwLock<std::collections::HashSet<String>>>,
    /// The bot's in-game name, used for coop sale filtering.
    pub ingame_name: Arc<RwLock<String>>,
    /// When true, the ManagingOrders handler also cancels open orders (startup mode).
    manage_orders_cancel_open: Arc<AtomicBool>,
    /// When set, the ManageOrders handler targets a specific order for cancellation.
    manage_orders_target_item: Arc<RwLock<Option<crate::types::BazaarOrderTarget>>>,
    /// Cancel open bazaar orders when they are older than this many minutes per million coins.
    /// 0 disables age-based cancellation in periodic ManageOrders runs.
    pub bazaar_order_cancel_minutes_per_million: u64,
    /// Updated whenever the bot opens the Manage/My Auctions GUI.
    cached_my_auctions_json: Arc<RwLock<Option<String>>>,
    /// Time when /viewauction was sent. Used for internal timing diagnostics.
    /// Shared with `BotClientState` so the event handler can compute elapsed time
    /// when "Putting coins in escrow" arrives.
    purchase_start_time: Arc<RwLock<Option<std::time::Instant>>>,
    /// Time when the BIN Auction View window opened for the current purchase.
    /// Buy speed is measured from here (view-open → coins-in-escrow) so it
    /// reflects the bot's act-on-open speed rather than the /viewauction RTT.
    bin_view_open_time: Arc<RwLock<Option<std::time::Instant>>>,
    /// Shared AH-pause flag so ManageOrders can self-abort when AH flips are incoming.
    pub bazaar_flips_paused: Arc<AtomicBool>,
    /// Buffer of Hypixel chat messages to send as a chatBatch to Coflnet WebSocket.
    /// Drained periodically and sent as `{"type":"chatBatch","data":"[...]"}`.
    pub chat_batch_buffer: Arc<RwLock<Vec<String>>>,
    /// Cached GUI window JSON for the web panel game view.
    cached_window_json: Arc<RwLock<Option<String>>>,
    /// Set when inventory is full (stashed items / no space to claim).
    /// Shared with `BotClientState` so `main.rs` can check before enqueuing ManageOrders.
    inventory_full: Arc<AtomicBool>,
    /// Cached count of empty player inventory slots (shared with BotClientState).
    /// Updated on every inventory rebuild.
    cached_empty_player_slots: Arc<std::sync::atomic::AtomicU8>,
    /// Shared reference to the command queue so the startup workflow can enqueue
    /// commands (CheckCookie, ManageOrders, ClaimSoldItem, ClaimPurchasedItem)
    /// through the proper queue instead of directly driving bot state.
    command_queue: Arc<RwLock<Option<CommandQueue>>>,
    /// Set to true while the startup workflow is running. Checked by flip handlers
    /// to block bazaar flips during startup (since bot state cycles through
    /// Idle between queued startup commands).
    startup_in_progress: Arc<AtomicBool>,
    /// Whether bazaar flips are enabled in the config.  Used by the startup
    /// workflow to decide whether to cancel all open bazaar orders.
    pub enable_bazaar_flips: Arc<AtomicBool>,
    /// Ensures the dedicated command processor is only spawned once, using the
    /// first live Azalea `Client` handle delivered to `event_handler`.
    command_processor_started: Arc<AtomicBool>,
    /// Set to true to request a clean disconnect from Hypixel.
    /// The command processor polls this flag and calls `bot.disconnect()` when set.
    disconnect_requested: Arc<AtomicBool>,
}
#[derive(Debug, Clone)]
pub enum BotEvent {
    /// Bot logged in successfully
    Login,
    /// Bot spawned in world
    Spawn,
    /// Chat message received
    ChatMessage(String),
    /// Window opened (window_id, window_type, title)
    WindowOpen(u8, String, String),
    /// Window closed
    WindowClose,
    /// Bot disconnected (reason)
    Disconnected(String),
    /// Bot kicked (reason)
    Kicked(String),
    /// Startup workflow completed - bot is ready to accept flips
    StartupComplete {
        /// Number of bazaar orders cancelled during startup
        orders_cancelled: u64,
    },
    /// Item purchased from AH
    ItemPurchased {
        item_name: String,
        price: u64,
        buy_speed_ms: Option<u64>,
        via_bed: Option<bool>,
        /// Epoch-ms when "Putting coins in escrow..." was received.
        purchased_at_ms: Option<i64>,
        /// Auction id of the BIN listing that was purchased.
        auction_uuid: Option<String>,
        /// Purse snapshot taken when the purchase chat line arrived.
        purse: Option<u64>,
    },
    /// Item sold on AH
    ItemSold {
        item_name: String,
        price: u64,
        buyer: String,
        /// Auction id from the sold chat clickEvent (/viewauction <uuid>).
        auction_uuid: Option<String>,
        /// Purse snapshot taken when the sold chat line arrived.
        purse: Option<u64>,
    },
    /// Bazaar order placed successfully
    BazaarOrderPlaced {
        item_name: String,
        amount: u64,
        price_per_unit: f64,
        is_buy_order: bool,
        /// Purse snapshot taken when the order was placed.
        purse: Option<u64>,
    },
    /// AH BIN auction listed successfully
    AuctionListed {
        item_name: String,
        starting_bid: u64,
        duration_hours: u64,
        /// Auction id extracted from the listing confirmation when present.
        auction_uuid: Option<String>,
        /// Purse snapshot taken when the listing confirmation arrived.
        purse: Option<u64>,
    },
    /// A bazaar buy/sell order was fully filled and is ready to collect.
    /// Carries the parsed item name and order type so the tracker can mark
    /// the order as filled without opening the GUI.
    BazaarOrderFilled {
        item_name: String,
        is_buy_order: bool,
    },
    /// A bazaar order was collected (filled items/coins claimed) during ManageOrders.
    BazaarOrderCollected {
        item_name: String,
        is_buy_order: bool,
        /// Actual quantity claimed from this collection.  `None` when the
        /// filled amount could not be determined (falls back to the tracker's
        /// original order amount).
        claimed_amount: Option<u64>,
        /// Purse snapshot taken when the collection was confirmed.
        purse: Option<u64>,
    },
    /// A bazaar order was cancelled during ManageOrders.
    BazaarOrderCancelled {
        item_name: String,
        is_buy_order: bool,
        /// When `true`, a `BazaarOrderCollected` event was already emitted for
        /// this same order (partial collect followed by cancel).  The handler
        /// should NOT call `remove_order` again because the collected event
        /// already removed the tracker entry.
        already_collected: bool,
        /// Purse snapshot taken when the cancellation was confirmed.
        purse: Option<u64>,
    },
    /// An auction was cancelled via the web GUI
    AuctionCancelled {
        item_name: String,
        starting_bid: u64,
        /// Auction id from the cancel chat clickEvent when present.
        auction_uuid: Option<String>,
        /// Purse snapshot taken when the cancellation was confirmed.
        purse: Option<u64>,
    },
    /// Listing refused because the resolved slot's stack size differs from the
    /// count the listing price was computed for (see `stack_price_mismatch`).
    AuctionRefusedStacked {
        item_name: String,
        count: u32,
        priced_count: u32,
    },
    /// Reconciliation snapshot: the set of orders visible in the in-game
    /// Bazaar Orders window.  Each entry is (item_name, is_buy_order, amount, price_per_unit).
    /// The tracker should remove any orders not in this list.
    BazaarOrdersSnapshot {
        ingame_orders: Vec<(String, bool, u64, f64)>,
    },
    /// "You cannot view this auction!" was received — no active booster cookie.
    /// The bot cannot function; the user must manually buy a cookie.
    NoCookieDetected,
}

impl BotClient {
    /// Create a new bot client instance
    pub fn new() -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        // The window id, bot state and web Game View cache are shared with the
        // handlers so any close (even one the server never echoes) clears them.
        let last_window_id = Arc::new(RwLock::new(0u8));
        let state = Arc::new(RwLock::new(BotState::GracePeriod));
        let cached_window_json = Arc::new(RwLock::new(None));

        Self {
            state: state.clone(),
            action_counter: Arc::new(RwLock::new(1)),
            last_window_id: last_window_id.clone(),
            handlers: Arc::new(BotEventHandlers::with_shared_state(
                last_window_id,
                state,
                cached_window_json.clone(),
            )),
            event_tx,
            event_rx: Arc::new(tokio::sync::Mutex::new(event_rx)),
            command_tx,
            command_rx: Arc::new(tokio::sync::Mutex::new(command_rx)),
            scoreboard_scores: Arc::new(RwLock::new(HashMap::new())),
            sidebar_objective: Arc::new(RwLock::new(None)),
            scoreboard_teams: Arc::new(RwLock::new(HashMap::new())),
            manage_orders_cancelled: Arc::new(RwLock::new(0)),
            bazaar_at_limit: Arc::new(AtomicBool::new(false)),
            bazaar_daily_limit: Arc::new(AtomicBool::new(false)),
            auction_at_limit: Arc::new(AtomicBool::new(false)),
            auction_slot_blocked: Arc::new(AtomicBool::new(false)),
            auction_stuck_item_retries: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            bazaar_order_rejected: Arc::new(AtomicBool::new(false)),
            cached_inventory_json: Arc::new(RwLock::new(None)),
            auto_cookie_hours: Arc::new(RwLock::new(0)),
            bedtiming: false,
            skip: false,
            bed_skip: false,
            bed_spam_click_delay: 100,
            insta_sell_item: Arc::new(RwLock::new(None)),
            bed_pre_click_ms: 100,
            active_auction_listings: Arc::new(RwLock::new(std::collections::HashSet::new())),
            ingame_name: Arc::new(RwLock::new(String::new())),
            manage_orders_cancel_open: Arc::new(AtomicBool::new(false)),
            manage_orders_target_item: Arc::new(RwLock::new(None)),
            bazaar_order_cancel_minutes_per_million: 5,
            cached_my_auctions_json: Arc::new(RwLock::new(None)),
            purchase_start_time: Arc::new(RwLock::new(None)),
            bin_view_open_time: Arc::new(RwLock::new(None)),
            bazaar_flips_paused: Arc::new(AtomicBool::new(false)),
            chat_batch_buffer: Arc::new(RwLock::new(Vec::new())),
            cached_window_json,
            inventory_full: Arc::new(AtomicBool::new(false)),
            cached_empty_player_slots: Arc::new(std::sync::atomic::AtomicU8::new(36)),
            command_queue: Arc::new(RwLock::new(None)),
            startup_in_progress: Arc::new(AtomicBool::new(false)),
            enable_bazaar_flips: Arc::new(AtomicBool::new(true)),
            command_processor_started: Arc::new(AtomicBool::new(false)),
            disconnect_requested: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Connect to Hypixel with Microsoft authentication
    ///
    /// Uses Azalea 0.16's ClientBuilder API to:
    /// - Authenticate with Microsoft account
    /// - Connect to mc.hypixel.net
    /// - Set up event handlers for chat, window, and inventory events
    ///
    /// # Arguments
    ///
    /// * `username` - Ingame username for connection
    /// * `ws_client` - Optional WebSocket client for inventory uploads
    ///
    /// # Example
    ///
    /// ```no_run
    /// use frikadellen_baf::bot::BotClient;
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let mut bot = BotClient::new();
    ///     bot.connect("email@example.com".to_string(), None).await.unwrap();
    /// }
    /// ```
    pub async fn connect(
        &mut self,
        username: String,
        ws_client: Option<CoflWebSocket>,
    ) -> Result<()> {
        info!("Connecting to Hypixel as: {}", username);

        // Keep state at GracePeriod (matches TypeScript's initial `bot.state = 'gracePeriod'`).
        // GracePeriod allows commands – only the active startup-workflow state (Startup) blocks them.
        // State transitions:  GracePeriod -> Idle  (via Login timeout or chat detection)
        //                      -> Startup           (only if an active startup workflow runs)
        //                      -> Idle              (after startup workflow completes)

        // Authenticate with Microsoft
        let account = Account::microsoft(&username)
            .await
            .map_err(|e| anyhow!("Failed to authenticate with Microsoft: {}", e))?;

        info!("Microsoft authentication successful");
        if self.bedtiming && self.bed_skip {
            super::bed_skip_clock::start();
        }

        // Create the handler state
        let handler_state = BotClientState {
            bot_state: self.state.clone(),
            handlers: self.handlers.clone(),
            event_tx: self.event_tx.clone(),
            action_counter: self.action_counter.clone(),
            last_window_id: self.last_window_id.clone(),
            command_rx: self.command_rx.clone(),
            joined_skyblock: Arc::new(RwLock::new(false)),
            teleported_to_island: Arc::new(RwLock::new(false)),
            skyblock_join_time: Arc::new(RwLock::new(None)),
            ws_client,
            claiming_purchased: Arc::new(RwLock::new(false)),
            claim_sold_uuid: Arc::new(RwLock::new(None)),
            claim_sold_uuid_queue: Arc::new(RwLock::new(VecDeque::new())),
            bazaar_item_name: Arc::new(RwLock::new(String::new())),
            bazaar_amount: Arc::new(RwLock::new(0)),
            bazaar_price_per_unit: Arc::new(RwLock::new(0.0)),
            bazaar_is_buy_order: Arc::new(RwLock::new(true)),
            bazaar_step: Arc::new(RwLock::new(BazaarStep::Initial)),
            auction_item_name: Arc::new(RwLock::new(String::new())),
            auction_starting_bid: Arc::new(RwLock::new(0)),
            auction_priced_count: Arc::new(RwLock::new(1)),
            auction_duration_hours: Arc::new(RwLock::new(24)),
            auction_item_slot: Arc::new(RwLock::new(None)),
            auction_item_id: Arc::new(RwLock::new(None)),
            auction_step: Arc::new(RwLock::new(AuctionStep::Initial)),
            auction_sell_aborted: Arc::new(AtomicBool::new(false)),
            auction_stuck_item_retries: self.auction_stuck_item_retries.clone(),
            scoreboard_scores: self.scoreboard_scores.clone(),
            sidebar_objective: self.sidebar_objective.clone(),
            scoreboard_teams: self.scoreboard_teams.clone(),
            manage_orders_cancelled: self.manage_orders_cancelled.clone(),
            bazaar_at_limit: self.bazaar_at_limit.clone(),
            bazaar_daily_limit: self.bazaar_daily_limit.clone(),
            auction_at_limit: self.auction_at_limit.clone(),
            auction_slot_blocked: self.auction_slot_blocked.clone(),
            bazaar_order_rejected: self.bazaar_order_rejected.clone(),
            purchase_start_time: self.purchase_start_time.clone(),
            bin_view_open_time: self.bin_view_open_time.clone(),
            last_buy_speed_ms: Arc::new(RwLock::new(None)),
            last_buy_via_bed: Arc::new(RwLock::new(None)),
            last_buy_escrow_at_ms: Arc::new(RwLock::new(None)),
            grace_period_spam_active: Arc::new(AtomicBool::new(false)),
            pending_purchase_at_ms: Arc::new(RwLock::new(None)),
            manual_viewauction_at: Arc::new(RwLock::new(None)),
            bed_timing_active: Arc::new(AtomicBool::new(false)),
            skip_click_sent: Arc::new(AtomicBool::new(false)),
            escrow_seen: Arc::new(AtomicBool::new(false)),
            fast_buy_clicked: Arc::new(AtomicBool::new(false)),
            instant_buy: Arc::new(AtomicI32::new(INSTANT_BUY_OFF)),
            slot_data_notify: Arc::new(tokio::sync::Notify::new()),
            window_open_notify: Arc::new(tokio::sync::Notify::new()),
            window_open_info: Arc::new(RwLock::new(None)),
            cached_inventory_json: self.cached_inventory_json.clone(),
            auto_cookie_hours: self.auto_cookie_hours.clone(),
            bedtiming: self.bedtiming,
            skip: self.skip,
            bed_skip: self.bed_skip,
            bed_spam_click_delay: self.bed_spam_click_delay,
            cookie_time_secs: Arc::new(RwLock::new(0)),
            cookie_step: Arc::new(RwLock::new(CookieStep::Initial)),
            command_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            inventory_full: self.inventory_full.clone(),
            cached_empty_player_slots: self.cached_empty_player_slots.clone(),
            insta_sell_item: self.insta_sell_item.clone(),
            bed_pre_click_ms: self.bed_pre_click_ms,
            active_auction_listings: self.active_auction_listings.clone(),
            ingame_name: self.ingame_name.clone(),
            manage_orders_cancel_open: self.manage_orders_cancel_open.clone(),
            manage_orders_target_item: self.manage_orders_target_item.clone(),
            bazaar_order_cancel_minutes_per_million: self.bazaar_order_cancel_minutes_per_million,
            managing_order_context: Arc::new(RwLock::new(None)),
            cached_my_auctions_json: self.cached_my_auctions_json.clone(),
            manage_orders_processed: Arc::new(RwLock::new(std::collections::HashSet::new())),
            cancel_auction_item_name: Arc::new(RwLock::new(String::new())),
            cancel_auction_starting_bid: Arc::new(RwLock::new(0)),
            cancel_auction_relist: Arc::new(RwLock::new(None)),
            cancel_auction_inventory_baseline: Arc::new(RwLock::new(None)),
            pending_purchases: Arc::new(RwLock::new(VecDeque::new())),
            manage_orders_deadline: Arc::new(RwLock::new(None)),
            bazaar_flips_paused: self.bazaar_flips_paused.clone(),
            chat_batch_buffer: self.chat_batch_buffer.clone(),
            cached_window_json: self.cached_window_json.clone(),
            window_cache_rebuild_scheduled: Arc::new(AtomicBool::new(false)),
            inventory_cache_rebuild_scheduled: Arc::new(AtomicBool::new(false)),
            command_queue: self.command_queue.clone(),
            startup_in_progress: self.startup_in_progress.clone(),
            enable_bazaar_flips: self.enable_bazaar_flips.clone(),
            order_cancel_failures: Arc::new(RwLock::new(HashMap::new())),
            command_processor_started: self.command_processor_started.clone(),
            disconnect_requested: self.disconnect_requested.clone(),
        };

        // Build and start the client (this blocks until disconnection).
        // The PacketAcceleratorPlugin (ECS-level observers that fire during the
        // frame, bypassing the Event::Packet pipeline) is rebuilt per connection
        // attempt inside the loop below from the shared Notify/info Arcs.
        let handler_state_clone = handler_state.clone();
        // azalea 0.16 removed the built-in auto-reconnect plugin, so we drive
        // reconnection ourselves here. `ClientBuilder::start()` returns when the
        // client disconnects; we then reconnect after a short delay UNLESS the
        // disconnect was intentional (a humanization rest break, signalled by
        // `disconnect_requested`). Bans are handled elsewhere: the
        // `BotEvent::Disconnected` handler in main.rs detects them and calls
        // `process::exit`, which tears down this loop before it can rejoin.
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new()
                .expect("Failed to create tokio runtime for bot - this should never happen unless system resources are exhausted");
            rt.block_on(async move {
                loop {
                    // Space logins like a player would, across restarts too
                    // (see login_pacing): the first one after a long pause
                    // goes at once, a crash loop backs off.
                    let wait = crate::login_pacing::wait_before_login();
                    if !wait.is_zero() {
                        info!(
                            "[Reconnect] Waiting {}s before logging in (login pacing)",
                            wait.as_secs()
                        );
                        tokio::time::sleep(wait).await;
                    }
                    crate::login_pacing::record_attempt();
                    let stable_timer = tokio::spawn(async {
                        tokio::time::sleep(crate::login_pacing::STABLE_AFTER).await;
                        crate::login_pacing::mark_stable();
                    });
                    // Rebuild the accelerator plugin each attempt: it only wraps
                    // the shared Arcs held by BotClientState.
                    let plugin = PacketAcceleratorPlugin::new(handler_state_clone.clone());
                    let exit_result = {
                        let mut join_opts = azalea::JoinOpts::default();
                        // Route the game connection AND the Mojang session
                        // server through the configured SOCKS5 proxy. Without
                        // this Hypixel (and Mojang) only ever see the default
                        // interface's IP, which defeats per-IP separation.
                        if let Some(proxy) = crate::utils::proxy::azalea_proxy() {
                            info!(
                                "[Connect] Using SOCKS5 proxy {} for the Minecraft connection",
                                proxy
                            );
                            join_opts = join_opts.proxy(proxy);
                        }
                        ClientBuilder::new_without_plugins()
                            // Same plugin set `ClientBuilder::new()` gives us, minus
                            // `AcceptResourcePacksPlugin`: that one answers a pack request
                            // with Accepted + SuccessfullyLoaded inside the same ECS update
                            // without downloading anything, which no real client can do.
                            // Ours delays the "finished loading" reply to a plausible span
                            // and logs the request. See `bot/resource_packs.rs`.
                            .add_plugins(azalea::DefaultPlugins)
                            .add_plugins(
                                azalea::bot::DefaultBotPlugins.build().disable::<
                                    azalea::accept_resource_packs::AcceptResourcePacksPlugin,
                                >(),
                            )
                            .add_plugins(crate::bot::RealisticResourcePacksPlugin)
                            .add_plugins(plugin)
                            .set_handler(event_handler)
                            .set_state(handler_state_clone.clone())
                            .start_with_opts(account.clone(), "mc.hypixel.net", join_opts)
                            .await
                    };

                    stable_timer.abort();
                    match exit_result {
                        AppExit::Success => info!("Bot client exited (disconnected)"),
                        AppExit::Error(code) => {
                            error!("Bot client exited with error code: {:?}", code)
                        }
                    }

                    // Intentional disconnect (rest break): do not reconnect — the
                    // humanization flow restarts the whole process afterwards.
                    if handler_state_clone
                        .disconnect_requested
                        .load(Ordering::Acquire)
                    {
                        info!("[Reconnect] Intentional disconnect — staying offline");
                        break;
                    }

                    // Bad disconnect (timeout/kick/network): reconnect, paced at
                    // the top of the loop.
                    warn!("[Reconnect] Bot disconnected unexpectedly — reconnecting");
                }
            });
        });

        // Wait for connection to establish
        tokio::time::sleep(tokio::time::Duration::from_secs(CONNECTION_WAIT_SECONDS)).await;

        info!("Bot connection initiated");

        Ok(())
    }

    /// Get current bot state
    pub fn state(&self) -> BotState {
        *self.state.read()
    }

    /// Set bot state
    pub fn set_state(&self, new_state: BotState) {
        let old_state = *self.state.read();
        *self.state.write() = new_state;
        info!("Bot state changed: {:?} -> {:?}", old_state, new_state);
    }

    /// Set the AUTO_COOKIE hours threshold. Pass `config.auto_cookie` before calling `connect()`.
    pub fn set_auto_cookie_hours(&self, hours: u64) {
        *self.auto_cookie_hours.write() = hours;
    }

    /// Get the event handlers
    pub fn handlers(&self) -> Arc<BotEventHandlers> {
        self.handlers.clone()
    }

    /// Wait for next event
    pub async fn next_event(&self) -> Option<BotEvent> {
        self.event_rx.lock().await.recv().await
    }

    /// Send a command to the bot for execution
    ///
    /// This queues a command to be executed by the bot event handler.
    /// Commands are processed in the context of the Azalea client where
    /// chat messages and window clicks can be sent.
    pub fn send_command(&self, command: QueuedCommand) -> Result<()> {
        self.command_tx
            .send(command)
            .map_err(|e| anyhow!("Failed to send command to bot: {}", e))
    }

    /// Get the current action counter value
    ///
    /// The action counter is incremented with each window click to prevent
    /// server-side bot detection. This matches the TypeScript implementation's
    /// anti-cheat behavior.
    pub fn action_counter(&self) -> i16 {
        *self.action_counter.read()
    }

    /// Increment the action counter (for window clicks)
    pub fn increment_action_counter(&self) {
        *self.action_counter.write() += 1;
    }

    /// Get the last window ID
    pub fn last_window_id(&self) -> u8 {
        *self.last_window_id.read()
    }

    /// Set the last window ID
    pub fn set_last_window_id(&self, id: u8) {
        *self.last_window_id.write() = id;
    }

    /// Get the current SkyBlock scoreboard sidebar lines as a JSON-serializable array.
    ///
    /// Returns the lines sorted by score (descending), matching the TypeScript
    /// `bot.scoreboard.sidebar.items.map(item => item.displayName.getText(null).replace(item.name, ''))`.
    ///
    /// Returns an empty Vec if the sidebar objective is not yet known.
    pub fn get_scoreboard_lines(&self) -> Vec<String> {
        let sidebar = self.sidebar_objective.read();
        let sidebar_name = match sidebar.as_ref() {
            Some(name) => name.clone(),
            None => return Vec::new(),
        };
        drop(sidebar);
        let scores = self.scoreboard_scores.read();
        let objective = match scores.get(&sidebar_name) {
            Some(obj) => obj,
            None => return Vec::new(),
        };
        // Sort entries by score descending (matches mineflayer sidebar order)
        let mut entries: Vec<(&String, &(String, u32))> = objective.iter().collect();
        entries.sort_by_key(|a| std::cmp::Reverse(a.1 .1));
        // Build a member -> (prefix+suffix) lookup from team data for proper display
        let teams = self.scoreboard_teams.read();
        let mut member_display: HashMap<String, String> = HashMap::new();
        for (prefix, suffix, members) in teams.values() {
            let text = format!("{}{}", prefix, suffix);
            for member in members {
                member_display.insert(member.clone(), text.clone());
            }
        }
        drop(teams);
        entries
            .iter()
            .map(|(owner, (display, _))| {
                member_display
                    .get(owner.as_str())
                    .cloned()
                    .unwrap_or_else(|| display.clone())
            })
            .collect()
    }

    /// Parse the player's current purse from the SkyBlock scoreboard sidebar.
    ///
    /// Looks for a line matching "Purse: X" or "Piggy: X" (Hypixel uses "Piggy" in
    /// certain areas). Strips color codes and commas before parsing.
    /// Matches TypeScript `getCurrentPurse()` in BAF.ts.
    pub fn get_purse(&self) -> Option<u64> {
        for line in self.get_scoreboard_lines() {
            let clean = remove_mc_colors(&line);
            let trimmed = clean.trim();
            for prefix in &["Purse: ", "Piggy: "] {
                if let Some(rest) = trimmed.strip_prefix(prefix) {
                    let num_str = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .replace(',', "");
                    if let Ok(n) = num_str.parse::<u64>() {
                        return Some(n);
                    }
                }
            }
        }
        None
    }

    /// Return the last cached player-inventory JSON, if one has been built yet.
    ///
    /// The cache is updated on every `ContainerSetContent` and `ContainerSetSlot`
    /// packet for the player-inventory window so that it is always available without
    /// requiring a command-queue slot.  Matching TypeScript BAF.ts `getInventory`
    /// handler which calls `JSON.stringify(bot.inventory)` directly.
    pub fn get_cached_inventory_json(&self) -> Option<String> {
        self.cached_inventory_json.read().clone()
    }

    /// Get the cached GUI window JSON for the web panel "Game View" tab.
    ///
    /// The cached snapshot can be slightly behind a state transition (e.g. the
    /// claim flow closes the window and then drops to Idle), so stamp the live
    /// bot state onto it instead of serving the state from when it was cached.
    pub fn get_cached_window_json(&self) -> Option<String> {
        let cached = self.cached_window_json.read().clone();
        let live_state = format!("{:?}", *self.state.read());
        match cached {
            Some(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(mut value) => {
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert(
                            "botState".to_string(),
                            serde_json::Value::String(live_state),
                        );
                    }
                    Some(value.to_string())
                }
                Err(_) => Some(raw),
            },
            None => None,
        }
    }

    /// Return the last cached "My Auctions" JSON, extracted from the in-game
    /// Manage Auctions GUI. Returns `None` if the bot has not opened the
    /// My Auctions window yet.
    pub fn get_cached_my_auctions_json(&self) -> Option<String> {
        self.cached_my_auctions_json.read().clone()
    }

    /// Returns the number of items currently tracked as active auction listings.
    ///
    /// Prefers the cached "Manage Auctions" GUI data (the same source the web
    /// panel uses — ground truth from Hypixel) and falls back to the in-memory
    /// chat-tracked set only when no GUI snapshot exists yet. The chat-tracked
    /// set alone under-counts (lost on restart, misses manual and /cofl sell
    /// listings) and over-counts (never sees expirations), which made webhook
    /// counts diverge from the web panel.
    pub fn active_auction_count(&self) -> usize {
        if let Some(cached) = self.get_cached_my_auctions_json() {
            if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&cached) {
                return arr
                    .iter()
                    .filter(|a| a.get("status").and_then(|s| s.as_str()) == Some("active"))
                    .count();
            }
        }
        self.active_auction_listings.read().len()
    }

    /// Total coins locked in ACTIVE auction listings ("waiting to sell") and
    /// the count of them, parsed in one pass from the cached Manage Auctions
    /// GUI. Used to report account WORTH (purse + locked) and auction-slot
    /// usage to the finder so it can size flips to the true account size and
    /// avoid overfilling the auction house. Returns (0, 0) when no GUI snapshot
    /// exists yet.
    pub fn active_listing_value_and_count(&self) -> (u64, usize) {
        if let Some(cached) = self.get_cached_my_auctions_json() {
            if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&cached) {
                let mut value: u64 = 0;
                let mut count: usize = 0;
                for a in &arr {
                    if a.get("status").and_then(|s| s.as_str()) == Some("active") {
                        count += 1;
                        value = value.saturating_add(
                            a.get("starting_bid").and_then(|v| v.as_u64()).unwrap_or(0),
                        );
                    }
                }
                return (value, count);
            }
        }
        (0, 0)
    }

    /// Returns true if the bazaar order limit has been hit and not yet cleared.
    pub fn is_bazaar_at_limit(&self) -> bool {
        self.bazaar_at_limit.load(Ordering::Relaxed)
    }

    /// Returns true if the bazaar daily sell value limit has been hit.
    pub fn is_bazaar_daily_limit(&self) -> bool {
        self.bazaar_daily_limit.load(Ordering::Relaxed)
    }

    /// Clears the bazaar daily sell value limit flag (e.g. at 0:00 UTC reset).
    pub fn clear_bazaar_daily_limit(&self) {
        self.bazaar_daily_limit.store(false, Ordering::Relaxed);
    }

    /// Clears the bazaar order-limit flag.  Used by the idle-inventory
    /// failsafe to unstick accounts whose limit flag became stale (e.g.
    /// the collection chat message was missed).
    pub fn clear_bazaar_at_limit(&self) {
        self.bazaar_at_limit.store(false, Ordering::Relaxed);
    }

    /// Returns true if the auction house limit has been hit and not yet cleared.
    /// Used by `main.rs` to skip SellToAuction commands when at the cap.
    pub fn is_auction_at_limit(&self) -> bool {
        self.auction_at_limit.load(Ordering::Relaxed)
    }

    /// Returns true if the auction slot is blocked due to a stuck item.
    /// Prevents SellToAuction commands until cleared by a ClaimSold or
    /// ManageOrders cycle.
    pub fn is_auction_slot_blocked(&self) -> bool {
        self.auction_slot_blocked.load(Ordering::Relaxed)
    }

    /// Clear the auction-slot-blocked flag after a successful claim or manage cycle.
    /// Also resets the stuck-item retry counter so subsequent SellToAuction commands
    /// get a fresh set of retries.
    pub fn clear_auction_slot_blocked(&self) {
        self.auction_slot_blocked.store(false, Ordering::Relaxed);
        self.auction_stuck_item_retries.store(0, Ordering::Relaxed);
    }

    /// Clear the auction-at-limit flag so the bot retries listing.
    /// Called by the idle-inventory failsafe — AH slots may have freed up
    /// from expired auctions without triggering an ItemSold event.
    pub fn clear_auction_at_limit(&self) {
        self.auction_at_limit.store(false, Ordering::Relaxed);
    }

    /// Request the bot to disconnect from Hypixel (web GUI "Disconnect" button).
    /// Sets the `disconnect_requested` flag so the command processor tears down
    /// the live TCP connection (`enforce_offline`) AND the reconnect loop stays
    /// offline instead of rejoining ~5s later. Also parks state at Idle for the
    /// UI. The flag is cleared only by the process restart the web "Reconnect"
    /// button performs.
    ///
    /// Without setting the flag this only set state=Idle, which left the live
    /// connection up (nothing tears it down on Idle) and told the AFK handler the
    /// bot was free — so the bot silently rejoined Hypixel on its own.
    pub fn disconnect(&self) {
        info!("[BotClient] Disconnect requested via web GUI — going offline and staying offline");
        self.disconnect_requested.store(true, Ordering::Release);
        self.set_state(BotState::Idle);
    }

    /// True once a manual/rest-break disconnect has been requested and the bot
    /// should stay offline. Watched by the AFK-return handler so it doesn't fight
    /// a deliberate disconnect by rejoining the island.
    pub fn is_disconnect_requested(&self) -> bool {
        self.disconnect_requested.load(Ordering::Acquire)
    }

    /// Request a clean TCP-level disconnect from the Hypixel server.
    /// Sets the `disconnect_requested` flag that the command-processor loop
    /// watches; the loop then calls `bot.disconnect()` on the live Azalea
    /// `Client`, which tears down the TCP connection.
    pub fn request_disconnect(&self) {
        info!("[BotClient] Requesting Azalea disconnect");
        self.disconnect_requested.store(true, Ordering::Release);
    }

    /// Returns true if inventory is full (items stashed / no space to claim).
    /// Also checks the cached empty-slot count: if the inventory has free
    /// slots the flag is auto-cleared so stale "stashed away" reminders
    /// don't block BUY orders indefinitely.
    pub fn is_inventory_full(&self) -> bool {
        if !self.inventory_full.load(Ordering::Relaxed) {
            return false;
        }
        // Reality-check: the flag might be stale after a manual instasell.
        let empty = self.cached_empty_player_slots.load(Ordering::Relaxed);
        if empty >= MIN_FREE_SLOTS_FOR_BUY {
            info!(
                "[Inventory] Clearing stale inventory_full flag — cached {} empty slots",
                empty
            );
            self.inventory_full.store(false, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Clear the inventory-full flag.  Called by the periodic order-check
    /// timer after a cooldown so that ManageOrders can retry BUY collection.
    pub fn clear_inventory_full(&self) {
        self.inventory_full.store(false, Ordering::Relaxed);
    }

    /// Returns true if inventory is near full (≤ NEAR_FULL_SLOT_THRESHOLD
    /// empty slots).  Used to stop claiming purchased items (bids) proactively
    /// so the bot always has room to sell.
    pub fn is_inventory_near_full(&self) -> bool {
        let empty = self.cached_empty_player_slots.load(Ordering::Relaxed);
        empty <= NEAR_FULL_SLOT_THRESHOLD
    }

    /// Returns the number of empty player inventory slots (cached).
    /// Used to cap BUY order amounts for unstackable items so the bot
    /// doesn't try to buy more items than it can hold.
    pub fn empty_slot_count(&self) -> u8 {
        self.cached_empty_player_slots.load(Ordering::Relaxed)
    }

    /// Clear window tracking state so the bot is no longer associated with
    /// any open window.  Used during the AH flip countdown to ensure the
    /// bot is free to process incoming flips.  The server-side window will
    /// time out automatically.
    pub fn close_current_window(&self) {
        self.handlers.clear_window_tracking();
    }

    /// Returns true if the startup workflow is currently running.
    /// Used by flip handlers to block bazaar flips during startup.
    pub fn is_startup_in_progress(&self) -> bool {
        self.startup_in_progress.load(Ordering::Relaxed)
    }

    /// Set the shared command queue so the startup workflow can enqueue commands.
    /// Must be called before `connect()`.
    pub fn set_command_queue(&self, queue: CommandQueue) {
        *self.command_queue.write() = Some(queue);
    }

    /// Drain the buffered chat messages for a chatBatch upload.
    /// Returns the messages collected since the last drain (may be empty).
    pub fn drain_chat_batch(&self) -> Vec<String> {
        let mut buf = self.chat_batch_buffer.write();
        std::mem::take(&mut *buf)
    }

    /// Record the current instant as the buy-speed start time.
    /// Called from execute_command right before /viewauction is sent,
    /// so buy speed measures **command-send → coins-in-escrow**.
    pub fn mark_purchase_start(&self) {
        *self.purchase_start_time.write() = Some(std::time::Instant::now());
    }

    /// Documentation for sending chat messages
    ///
    /// **Important**: This method cannot be called directly because the azalea Client
    /// is not accessible from outside event handlers. Chat messages must be sent from
    /// within the event_handler where the Client is available.
    ///
    /// # Example (within event_handler)
    ///
    /// ```no_run
    /// # use azalea::prelude::*;
    /// # async fn example(bot: Client) {
    /// // Inside the event handler:
    /// bot.write_chat_packet("/bz");
    /// # }
    /// ```
    #[deprecated(
        note = "Cannot be called from outside event handlers. Use the Client directly within event_handler. See method documentation for example."
    )]
    pub async fn chat(&self, _message: &str) -> Result<()> {
        Err(anyhow!(
            "chat() cannot be called from outside event handlers. \
             The azalea Client is only accessible within event_handler. \
             See the method documentation for how to send chat messages."
        ))
    }

    /// Documentation for clicking window slots
    ///
    /// **Important**: This method cannot be called directly because the azalea Client
    /// is not accessible from outside event handlers. Window clicks must be sent from
    /// within the event_handler where the Client is available.
    ///
    /// # Arguments
    ///
    /// * `slot` - The slot number to click (0-indexed)
    /// * `button` - Mouse button (0 = left, 1 = right, 2 = middle)
    /// * `click_type` - Click operation type (Pickup, ShiftClick, etc.)
    ///
    /// # Example (within event_handler)
    ///
    /// ```no_run
    /// # use azalea::prelude::*;
    /// # use azalea_protocol::packets::game::s_container_click::ServerboundContainerClick;
    /// # use azalea_inventory::operations::ClickType;
    /// # async fn example(bot: Client, window_id: i32, slot: i16) {
    /// // Inside the event handler:
    /// let packet = ServerboundContainerClick {
    ///     container_id: window_id,
    ///     state_id: 0,
    ///     slot_num: slot,
    ///     button_num: 0,
    ///     click_type: ClickType::Pickup,
    ///     changed_slots: Default::default(),
    ///     carried_item: azalea_protocol::packets::game::s_container_click::HashedStack(None),
    /// };
    /// bot.write_packet(packet);
    /// # }
    /// ```
    #[deprecated(
        note = "Cannot be called from outside event handlers. Use the Client directly within event_handler. See method documentation for example."
    )]
    pub async fn click_window(
        &self,
        _slot: i16,
        _button: u8,
        _click_type: ClickType,
    ) -> Result<()> {
        Err(anyhow!(
            "click_window() cannot be called from outside event handlers. \
             The azalea Client is only accessible within event_handler. \
             See the method documentation for how to send window click packets."
        ))
    }

    /// Click the purchase button (slot 31) in BIN Auction View
    ///
    /// **Important**: See `click_window()` documentation. This method cannot be called
    /// from outside event handlers. Use the pattern shown there within event_handler.
    ///
    /// The purchase button is at slot 31 (gold ingot) in Hypixel's BIN Auction View.
    #[deprecated(
        note = "Cannot be called from outside event handlers. See click_window() documentation."
    )]
    pub async fn click_purchase(&self, _price: u64) -> Result<()> {
        Err(anyhow!(
            "click_purchase() cannot be called from outside event handlers. \
             See click_window() documentation for how to send window click packets."
        ))
    }

    /// Click the confirm button (slot 11) in Confirm Purchase window
    ///
    /// **Important**: See `click_window()` documentation. This method cannot be called
    /// from outside event handlers. Use the pattern shown there within event_handler.
    ///
    /// The confirm button is at slot 11 (green stained clay) in Hypixel's Confirm Purchase window.
    #[deprecated(
        note = "Cannot be called from outside event handlers. See click_window() documentation."
    )]
    pub async fn click_confirm(&self, _price: u64, _item_name: &str) -> Result<()> {
        Err(anyhow!(
            "click_confirm() cannot be called from outside event handlers. \
             See click_window() documentation for how to send window click packets."
        ))
    }
}

impl Default for BotClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Which step of the auction creation flow the bot is in.
/// Matches TypeScript's setPrice/durationSet flags in sellHandler.ts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuctionStep {
    #[default]
    Initial, // Just sent /ah, waiting for "Auction House"
    OpenManage,   // Clicked slot 15 in AH, waiting for "Manage Auctions"
    ClickCreate,  // Clicked "Create Auction" in Manage Auctions, waiting for "Create Auction"
    SelectBIN,    // Clicked slot 48 in "Create Auction", waiting for "Create BIN Auction"
    PriceSign,    // Clicked item + slot 31, sign expected (setPrice=false in TS)
    SetDuration,  // Price sign done; "Create BIN Auction" second visit → click slot 33
    DurationSign, // "Auction Duration" opened + slot 16 clicked; sign expected for duration
    ConfirmSell,  // Duration sign done; "Create BIN Auction" third visit → click slot 29
    FinalConfirm, // In "Confirm BIN Auction" → click slot 11
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BazaarStep {
    #[default]
    Initial,
    SearchResults,
    SelectOrderType,
    SetAmount,
    SetPrice,
    Confirm,
}

/// Sub-steps within the BuyingCookie state.
/// Matches TypeScript cookieHandler.ts buyCookie() flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CookieStep {
    #[default]
    Initial, // Sent /bz booster cookie, waiting for Bazaar window
    ItemDetail,       // Clicked cookie item (slot 11), waiting for detail window
    BuyConfirm,       // Clicked Buy Instantly (slot 10), waiting for confirm window
    WaitingForCookie, // Clicked Confirm, waiting for cookie to appear in inventory
    ConsumingCookie,  // Right-clicked cookie, waiting for cookie GUI window
}

/// State type for bot client event handler
#[derive(Clone, Component)]
pub struct BotClientState {
    pub bot_state: Arc<RwLock<BotState>>,
    pub handlers: Arc<BotEventHandlers>,
    pub event_tx: mpsc::UnboundedSender<BotEvent>,
    #[allow(dead_code)]
    pub action_counter: Arc<RwLock<i16>>,
    pub last_window_id: Arc<RwLock<u8>>,
    pub command_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<QueuedCommand>>>,
    /// Flag to track if we've joined SkyBlock
    pub joined_skyblock: Arc<RwLock<bool>>,
    /// Flag to track if we've teleported to island
    pub teleported_to_island: Arc<RwLock<bool>>,
    /// Time when we joined SkyBlock (for timeout detection)
    pub skyblock_join_time: Arc<RwLock<Option<tokio::time::Instant>>>,
    /// WebSocket client for sending messages (e.g., inventory uploads)
    #[allow(dead_code)]
    pub ws_client: Option<CoflWebSocket>,
    /// true = claiming purchased item, false = claiming sold item
    pub claiming_purchased: Arc<RwLock<bool>>,
    /// UUID for direct ClaimSoldItem flow (legacy single-value fallback)
    pub claim_sold_uuid: Arc<RwLock<Option<String>>>,
    /// Queue of sold-auction UUIDs extracted from chat clickEvent (/viewauction <uuid>).
    /// Keeps claim order stable when multiple auctions sell close together.
    pub claim_sold_uuid_queue: Arc<RwLock<VecDeque<String>>>,
    // ---- Bazaar order context (set in execute_command, read in window/sign handlers) ----
    /// Item name for current bazaar order
    pub bazaar_item_name: Arc<RwLock<String>>,
    /// Amount for current bazaar order
    pub bazaar_amount: Arc<RwLock<u64>>,
    /// Price per unit for current bazaar order
    pub bazaar_price_per_unit: Arc<RwLock<f64>>,
    /// true = buy order, false = sell offer
    pub bazaar_is_buy_order: Arc<RwLock<bool>>,
    /// Which step of the bazaar flow we're in
    pub bazaar_step: Arc<RwLock<BazaarStep>>,
    // ---- Auction creation context (set in execute_command, read in window/sign handlers) ----
    /// Item name for current auction listing
    pub auction_item_name: Arc<RwLock<String>>,
    /// Starting bid for current auction
    pub auction_starting_bid: Arc<RwLock<u64>>,
    /// Stack size `auction_starting_bid` was priced for (see `SellToAuction::priced_count`)
    pub auction_priced_count: Arc<RwLock<u32>>,
    /// Duration in hours for current auction
    pub auction_duration_hours: Arc<RwLock<u64>>,
    /// Mineflayer inventory slot (9-44) for item to auction
    pub auction_item_slot: Arc<RwLock<Option<u64>>>,
    /// ExtraAttributes.id of item to auction (for identity verification)
    pub auction_item_id: Arc<RwLock<Option<String>>>,
    /// Which step of the auction creation flow we're in
    pub auction_step: Arc<RwLock<AuctionStep>>,
    /// Set when Hypixel rejects auction item placement ("You already have an item in the
    /// auction slot!"). Checked before ConfirmSell/FinalConfirm to abort the flow and
    /// prevent listing the wrong item.
    pub auction_sell_aborted: Arc<AtomicBool>,
    /// Number of times the auction sell flow has been retried due to a stuck item in the
    /// auction slot.  Reset at the start of each SellToAuction command.  When this reaches
    /// MAX_AUCTION_STUCK_ITEM_RETRIES the bot gives up and goes Idle.
    pub auction_stuck_item_retries: Arc<std::sync::atomic::AtomicU8>,
    /// Scoreboard scores: objective_name -> (owner -> (display_text, score))
    pub scoreboard_scores: ScoreboardScores,
    /// Which objective is currently displayed in the sidebar slot
    pub sidebar_objective: Arc<RwLock<Option<String>>>,
    /// Team data for scoreboard rendering: team_name -> (prefix, suffix, members)
    pub scoreboard_teams: ScoreboardTeams,
    /// Count of bazaar orders cancelled during startup order management (shared with run_startup_workflow)
    pub manage_orders_cancelled: Arc<RwLock<u64>>,
    /// Set when Hypixel sends "You reached your maximum of XY Bazaar orders!".
    /// Cleared when an order fills. Prevents placing new orders while at the cap.
    pub bazaar_at_limit: Arc<AtomicBool>,
    /// Set when "[Bazaar] You reached the daily limit" is detected.
    /// Cleared on account switch or at 0:00 UTC daily reset.
    pub bazaar_daily_limit: Arc<AtomicBool>,
    /// Set when "Maximum auction count reached" is detected in the Manage Auctions GUI.
    /// Cleared when an auction is sold/claimed (slot freed). Prevents repeated
    /// SellToAuction → /ah → limit-detected → idle loops.
    pub auction_at_limit: Arc<AtomicBool>,
    /// Set after exhausting `MAX_AUCTION_STUCK_ITEM_RETRIES` — "You already have
    /// an item in the auction slot!" kept recurring.  Blocks SellToAuction commands
    /// until cleared by a ClaimSold / ManageOrders cycle.
    pub auction_slot_blocked: Arc<AtomicBool>,
    /// Set when the server rejects an order placement (e.g. "Your price isn't
    /// competitive enough").  Cleared before each confirm-click so only the
    /// response to the *current* placement attempt is captured.
    pub bazaar_order_rejected: Arc<AtomicBool>,
    /// Time when /viewauction was sent. Used for internal timing diagnostics.
    /// Shared with `BotClient` so main.rs can set it when the flip arrives.
    pub purchase_start_time: Arc<RwLock<Option<std::time::Instant>>>,
    /// Time when the BIN Auction View window opened for the current purchase —
    /// the start of the (new) buy-speed measurement.
    pub bin_view_open_time: Arc<RwLock<Option<std::time::Instant>>>,
    /// Buy speed in ms: from /viewauction sent to "Putting coins in escrow..."
    pub last_buy_speed_ms: Arc<RwLock<Option<u64>>>,
    /// How the last buy resolved: `Some(true)` if it went through a bed
    /// (grace-period) timing loop, `Some(false)` if it was an instant gold_nugget
    /// buy. Taken alongside `last_buy_speed_ms` when the purchase confirms.
    pub last_buy_via_bed: Arc<RwLock<Option<bool>>>,
    /// Epoch-ms timestamp when "Putting coins in escrow..." arrived for the
    /// current purchase. Carried into [`BotEvent::ItemPurchased`] so webhooks and
    /// the backend report the moment the purchase was accepted, not the later
    /// moment the "You purchased" chat line was handled.
    pub last_buy_escrow_at_ms: Arc<RwLock<Option<i64>>>,
    /// Set to true while a grace-period spam-click loop is running so a second
    /// chat message does not start a duplicate loop.
    pub grace_period_spam_active: Arc<AtomicBool>,
    /// Raw COFL `purchaseAt` epoch-ms timestamp from the flip.  Converted to a
    /// local `Instant` only when a bed (grace-period) is detected in the BIN
    /// Auction View **and** bedtiming mode is enabled.
    pub pending_purchase_at_ms: Arc<RwLock<Option<i64>>>,
    /// When a hand-sent `/viewauction` (web panel, console, COFL `execute`) last
    /// went out. A BIN Auction View that opens while Idle is only run through the
    /// buy flow if it follows one of these within [`MANUAL_VIEWAUCTION_TTL`];
    /// any other Idle auction view (a claim cut short, a stray click) is left alone.
    pub manual_viewauction_at: Arc<RwLock<Option<std::time::Instant>>>,
    /// Set to true while the bot is waiting for a bed (grace-period) to expire so
    /// the 5-second GUI watchdog does not incorrectly auto-close the BIN Auction View.
    pub bed_timing_active: Arc<AtomicBool>,
    /// Set when a skip-click (pre-click on predicted Confirm Purchase window) is sent.
    /// The Confirm Purchase handler checks this to avoid sending a duplicate reactive click.
    pub skip_click_sent: Arc<AtomicBool>,
    /// Set when "Putting coins in escrow..." arrives for the current purchase:
    /// a confirm click has landed and Hypixel is running the transaction. The
    /// Confirm Purchase handler must not send another confirm after this, even if
    /// the window is still open, or Hypixel runs a second escrow on the same
    /// auction. Cleared at the start of each purchase.
    pub escrow_seen: Arc<AtomicBool>,
    /// Set when the fast-path purchase task (spawned in execute_command, triggered
    /// by the ECS observer's window_open_notify) has already sent the buy-click
    /// and skip-click.  The Event::Packet handle_window_interaction checks this
    /// to avoid sending duplicate clicks.  Reset at the start of each purchase.
    pub fast_buy_clicked: Arc<AtomicBool>,
    /// Stage of the in-frame buy click for the purchase in flight
    /// ([`INSTANT_BUY_OFF`], [`INSTANT_BUY_AWAIT_VIEW`], or the auction view's
    /// container id while slot 31 is still empty). See [`instant_buy_on_packet`].
    pub instant_buy: Arc<AtomicI32>,
    /// Notified when ContainerSetSlot / ContainerSetContent arrives so the purchase
    /// handler can react instantly instead of polling every 10ms.
    pub slot_data_notify: Arc<tokio::sync::Notify>,
    /// Notified by the ECS-level MenuOpenedEvent observer (PacketAcceleratorPlugin).
    /// Fires during the ECS frame, bypassing the Event::Packet channel pipeline.
    pub window_open_notify: Arc<tokio::sync::Notify>,
    /// Most recent window open info, set by the ECS-level MenuOpenedEvent observer.
    /// Contains window_id, title, and timestamp.
    pub window_open_info: Arc<RwLock<Option<WindowOpenInfo>>>,
    /// Cached player-inventory JSON shared with BotClient for instant getInventory replies.
    pub cached_inventory_json: Arc<RwLock<Option<String>>>,
    /// AUTO_COOKIE config value (hours threshold to trigger a cookie buy). 0 = disabled.
    pub auto_cookie_hours: Arc<RwLock<u64>>,
    /// Config gate for purchaseAt-based bed (grace-period) timing mode.
    pub bedtiming: bool,
    /// Enable skip-click: pre-click confirm on predicted Confirm Purchase window.
    pub skip: bool,
    /// Enable bed skip: send one Buy + Confirm pair just after a timed bed lifts.
    pub bed_skip: bool,
    /// Interval in milliseconds for grace-period bed/gold_nugget click loops.
    pub bed_spam_click_delay: u64,
    /// Measured remaining cookie time in seconds (set during CheckingCookie).
    pub cookie_time_secs: Arc<RwLock<u64>>,
    /// Sub-step within the BuyingCookie flow.
    pub cookie_step: Arc<RwLock<CookieStep>>,
    /// Incremented at the start of every execute_command call so the 5-second GUI
    /// watchdog can detect whether a new command has started since the watched
    /// window was opened and skip the auto-close if so.
    pub command_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Set when "[Bazaar] You don't have the space required to claim that!" is
    /// received.  The ManageOrders loop reads this flag to stop trying to collect
    /// and log the remaining orders to pending_claims.log.
    pub inventory_full: Arc<AtomicBool>,
    /// Cached count of empty player inventory slots, updated on every inventory
    /// rebuild (ContainerSetContent / ContainerSetSlot).  Used to verify the
    /// inventory_full flag is not stale (e.g. after a manual instasell).
    pub cached_empty_player_slots: Arc<std::sync::atomic::AtomicU8>,
    /// Item name to instasell via bazaar "Sell Instantly" when inventory is dominated
    /// by one stackable item type. Set by ManageOrders, consumed by InstaSelling handler.
    pub insta_sell_item: Arc<RwLock<Option<String>>>,
    /// How many ms before bed timer expiry to start pre-clicking (default: 100).
    pub bed_pre_click_ms: u64,
    /// Items the bot has listed on the AH (by lowercase item name).
    /// Used to filter out coop member sales from our own sales.
    pub active_auction_listings: Arc<RwLock<std::collections::HashSet<String>>>,
    /// The bot's in-game name, used for coop sale filtering.
    pub ingame_name: Arc<RwLock<String>>,
    /// When true, the ManagingOrders handler also cancels open orders (startup mode).
    /// When false, it only collects filled orders and leaves open orders untouched.
    pub manage_orders_cancel_open: Arc<AtomicBool>,
    /// When set, the ManageOrders handler targets a specific order for cancellation
    /// instead of processing all orders.  Format: `(item_name, is_buy_order)`.
    /// Cleared at the start of each ManageOrders command.
    pub manage_orders_target_item: Arc<RwLock<Option<crate::types::BazaarOrderTarget>>>,
    /// Cancel open bazaar orders when they are older than this many minutes per million coins.
    /// 0 disables age-based cancellation in periodic ManageOrders runs.
    pub bazaar_order_cancel_minutes_per_million: u64,
    /// Context of the order currently being processed in the ManageOrders iteration.
    /// Stored when clicking an order in Branch B so that Branch C (separate "Order options"
    /// window) can apply the same `cancel_due_to_age` logic.
    /// Fields: `(is_buy, order_display_name, order_identity, filled_amount)` where
    /// `order_identity` is the `(is_buy, item_tag)` tuple used by
    /// `should_cancel_open_order_due_to_age()`, and `filled_amount` is the actual
    /// filled quantity parsed from the "Filled: X/Y" lore line.
    pub managing_order_context: ManagingOrderContext,
    /// Cached "My Auctions" JSON shared with BotClient for instant replies.
    pub cached_my_auctions_json: Arc<RwLock<Option<String>>>,
    /// Persistent set of processed order names (normalized, slot-index-free) across
    /// ManageOrders window re-navigations.  Prevents re-clicking/re-emitting events
    /// for orders that were already handled in an earlier `/bz` cycle.
    /// Cleared at the start of each ManageOrders command.
    pub manage_orders_processed: Arc<RwLock<std::collections::HashSet<String>>>,
    /// Item name of the auction to cancel (set by CancelAuction command).
    pub cancel_auction_item_name: Arc<RwLock<String>>,
    /// Starting bid of the auction to cancel (for accurate identification).
    pub cancel_auction_starting_bid: Arc<RwLock<i64>>,
    /// When the active cancellation is a finder-driven relist, the pending
    /// relist to execute after the cancel is confirmed.
    pub cancel_auction_relist: Arc<RwLock<Option<crate::types::RelistSpec>>>,
    /// In-flight /viewauction purchase contexts: `(auction_uuid, optional
    /// expected item name, queued_at)`. A small FIFO instead of one slot so a
    /// fast next purchase cannot overwrite the previous purchase's id before
    /// its "You purchased" chat line arrives.
    pub pending_purchases: PendingPurchaseQueue,
    /// Inventory count of the item before a RelistAuction cancel; the re-list
    /// append waits until the returned item increases this count.
    pub cancel_auction_inventory_baseline: Arc<RwLock<Option<u64>>>,
    /// Deadline for the current ManageOrders run. Set at the start of each
    /// ManageOrders command so that all window handlers (Branch A/B/C) can
    /// bail out early instead of waiting for the external 60-second timeout.
    pub manage_orders_deadline: Arc<RwLock<Option<tokio::time::Instant>>>,
    /// Shared AH-pause flag — when true, ManageOrders aborts early so AH
    /// flips can proceed without interference.
    pub bazaar_flips_paused: Arc<AtomicBool>,
    /// Buffer of Hypixel chat messages to send as a chatBatch to Coflnet WebSocket.
    pub chat_batch_buffer: Arc<RwLock<Vec<String>>>,
    /// Cached JSON of the currently-open GUI window (title, bot state, slot data).
    /// Updated on every OpenScreen / ContainerSetContent / ContainerClose event.
    /// The web panel polls this to show what the bot is currently "seeing".
    pub cached_window_json: Arc<RwLock<Option<String>>>,
    /// Debounce flag for `rebuild_cached_window_json` on `ContainerSetSlot` events.
    /// When true, a rebuild task is already scheduled; additional slot updates are
    /// coalesced into that single rebuild to avoid 100 % CPU during rapid updates.
    pub window_cache_rebuild_scheduled: Arc<AtomicBool>,
    /// Debounce flag for `rebuild_cached_inventory_json` on `ContainerSetSlot` events.
    /// Same pattern as `window_cache_rebuild_scheduled`: coalesces rapid per-slot
    /// updates into a single rebuild.
    pub inventory_cache_rebuild_scheduled: Arc<AtomicBool>,
    /// Shared reference to the command queue for the startup workflow.
    pub command_queue: Arc<RwLock<Option<CommandQueue>>>,
    /// Set while the startup workflow is running so flip handlers can block
    /// bazaar flips even when bot state briefly cycles through Idle between
    /// queued startup commands.
    pub startup_in_progress: Arc<AtomicBool>,
    /// Whether bazaar flips are enabled.  Shared with `BotClient` so the
    /// startup workflow can decide whether to cancel all open bazaar orders.
    pub enable_bazaar_flips: Arc<AtomicBool>,
    /// Persistent counter of cancel failures per order (normalized name → count).
    /// When a cancel attempt fails in Order options, the counter is incremented.
    /// After `MAX_CANCEL_RETRIES` failures for the same order, the order is skipped.
    /// Cleared on successful cancel or at the start of a `cancel_open` ManageOrders run.
    pub order_cancel_failures: Arc<RwLock<HashMap<String, u32>>>,
    /// Ensures the dedicated command processor is only spawned once.
    pub command_processor_started: Arc<AtomicBool>,
    /// Set to true to request a clean disconnect from Hypixel.
    /// The command processor polls this flag and calls `bot.disconnect()` when set.
    pub disconnect_requested: Arc<AtomicBool>,
}

impl Default for BotClientState {
    fn default() -> Self {
        let (event_tx, _) = mpsc::unbounded_channel();
        let (_, command_rx) = mpsc::unbounded_channel();
        // Shared with the handlers so a window close clears it. See
        // `BotEventHandlers::last_window_id`.
        let last_window_id = Arc::new(RwLock::new(0u8));
        let bot_state = Arc::new(RwLock::new(BotState::GracePeriod));
        let cached_window_json = Arc::new(RwLock::new(None));
        Self {
            bot_state: bot_state.clone(),
            handlers: Arc::new(BotEventHandlers::with_shared_state(
                last_window_id.clone(),
                bot_state,
                cached_window_json.clone(),
            )),
            event_tx,
            action_counter: Arc::new(RwLock::new(1)),
            last_window_id,
            command_rx: Arc::new(tokio::sync::Mutex::new(command_rx)),
            joined_skyblock: Arc::new(RwLock::new(false)),
            teleported_to_island: Arc::new(RwLock::new(false)),
            skyblock_join_time: Arc::new(RwLock::new(None)),
            ws_client: None,
            claiming_purchased: Arc::new(RwLock::new(false)),
            claim_sold_uuid: Arc::new(RwLock::new(None)),
            claim_sold_uuid_queue: Arc::new(RwLock::new(VecDeque::new())),
            bazaar_item_name: Arc::new(RwLock::new(String::new())),
            bazaar_amount: Arc::new(RwLock::new(0)),
            bazaar_price_per_unit: Arc::new(RwLock::new(0.0)),
            bazaar_is_buy_order: Arc::new(RwLock::new(true)),
            bazaar_step: Arc::new(RwLock::new(BazaarStep::Initial)),
            auction_item_name: Arc::new(RwLock::new(String::new())),
            auction_starting_bid: Arc::new(RwLock::new(0)),
            auction_priced_count: Arc::new(RwLock::new(1)),
            auction_duration_hours: Arc::new(RwLock::new(24)),
            auction_item_slot: Arc::new(RwLock::new(None)),
            auction_item_id: Arc::new(RwLock::new(None)),
            auction_step: Arc::new(RwLock::new(AuctionStep::Initial)),
            auction_sell_aborted: Arc::new(AtomicBool::new(false)),
            auction_stuck_item_retries: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            scoreboard_scores: Arc::new(RwLock::new(HashMap::new())),
            sidebar_objective: Arc::new(RwLock::new(None)),
            scoreboard_teams: Arc::new(RwLock::new(HashMap::new())),
            manage_orders_cancelled: Arc::new(RwLock::new(0)),
            bazaar_at_limit: Arc::new(AtomicBool::new(false)),
            bazaar_daily_limit: Arc::new(AtomicBool::new(false)),
            auction_at_limit: Arc::new(AtomicBool::new(false)),
            auction_slot_blocked: Arc::new(AtomicBool::new(false)),
            bazaar_order_rejected: Arc::new(AtomicBool::new(false)),
            purchase_start_time: Arc::new(RwLock::new(None)),
            bin_view_open_time: Arc::new(RwLock::new(None)),
            last_buy_speed_ms: Arc::new(RwLock::new(None)),
            last_buy_via_bed: Arc::new(RwLock::new(None)),
            last_buy_escrow_at_ms: Arc::new(RwLock::new(None)),
            grace_period_spam_active: Arc::new(AtomicBool::new(false)),
            pending_purchase_at_ms: Arc::new(RwLock::new(None)),
            manual_viewauction_at: Arc::new(RwLock::new(None)),
            bed_timing_active: Arc::new(AtomicBool::new(false)),
            skip_click_sent: Arc::new(AtomicBool::new(false)),
            escrow_seen: Arc::new(AtomicBool::new(false)),
            fast_buy_clicked: Arc::new(AtomicBool::new(false)),
            instant_buy: Arc::new(AtomicI32::new(INSTANT_BUY_OFF)),
            slot_data_notify: Arc::new(tokio::sync::Notify::new()),
            window_open_notify: Arc::new(tokio::sync::Notify::new()),
            window_open_info: Arc::new(RwLock::new(None)),
            cached_inventory_json: Arc::new(RwLock::new(None)),
            auto_cookie_hours: Arc::new(RwLock::new(0)),
            bedtiming: false,
            skip: false,
            bed_skip: false,
            bed_spam_click_delay: 100,
            cookie_time_secs: Arc::new(RwLock::new(0)),
            cookie_step: Arc::new(RwLock::new(CookieStep::Initial)),
            command_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            inventory_full: Arc::new(AtomicBool::new(false)),
            cached_empty_player_slots: Arc::new(std::sync::atomic::AtomicU8::new(36)),
            insta_sell_item: Arc::new(RwLock::new(None)),
            bed_pre_click_ms: 100,
            active_auction_listings: Arc::new(RwLock::new(std::collections::HashSet::new())),
            ingame_name: Arc::new(RwLock::new(String::new())),
            manage_orders_cancel_open: Arc::new(AtomicBool::new(false)),
            manage_orders_target_item: Arc::new(RwLock::new(None)),
            bazaar_order_cancel_minutes_per_million: 5,
            managing_order_context: Arc::new(RwLock::new(None)),
            cached_my_auctions_json: Arc::new(RwLock::new(None)),
            manage_orders_processed: Arc::new(RwLock::new(std::collections::HashSet::new())),
            cancel_auction_item_name: Arc::new(RwLock::new(String::new())),
            cancel_auction_starting_bid: Arc::new(RwLock::new(0)),
            cancel_auction_relist: Arc::new(RwLock::new(None)),
            cancel_auction_inventory_baseline: Arc::new(RwLock::new(None)),
            pending_purchases: Arc::new(RwLock::new(VecDeque::new())),
            manage_orders_deadline: Arc::new(RwLock::new(None)),
            bazaar_flips_paused: Arc::new(AtomicBool::new(false)),
            chat_batch_buffer: Arc::new(RwLock::new(Vec::new())),
            cached_window_json,
            window_cache_rebuild_scheduled: Arc::new(AtomicBool::new(false)),
            inventory_cache_rebuild_scheduled: Arc::new(AtomicBool::new(false)),
            command_queue: Arc::new(RwLock::new(None)),
            startup_in_progress: Arc::new(AtomicBool::new(false)),
            enable_bazaar_flips: Arc::new(AtomicBool::new(true)),
            order_cancel_failures: Arc::new(RwLock::new(HashMap::new())),
            command_processor_started: Arc::new(AtomicBool::new(false)),
            disconnect_requested: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl BotClientState {
    /// Read the player's current purse from the scoreboard sidebar.
    /// Mirrors BotClient::get_purse() for use within window/sign handlers.
    /// Uses team prefix+suffix display text (same as get_scoreboard_lines()) because
    /// Hypixel SkyBlock stores sidebar text in teams, not in the score display field.
    fn get_purse(&self) -> Option<u64> {
        let sidebar = self.sidebar_objective.read().clone()?;
        let scores = self.scoreboard_scores.read();
        let objective = scores.get(&sidebar)?;
        // Build member → display text map from teams (prefix+suffix), identical to
        // get_scoreboard_lines() so that the purse line is found the same way.
        let teams = self.scoreboard_teams.read();
        let mut member_display: HashMap<String, String> = HashMap::with_capacity(teams.len());
        for (prefix, suffix, members) in teams.values() {
            let text = format!("{}{}", prefix, suffix);
            for member in members {
                member_display.insert(member.clone(), text.clone());
            }
        }
        drop(teams);
        for (owner, (display, _)) in objective.iter() {
            let text = member_display
                .get(owner.as_str())
                .cloned()
                .unwrap_or_else(|| display.clone());
            let clean = remove_mc_colors(&text);
            for prefix in &["Purse: ", "Piggy: "] {
                if let Some(rest) = clean.trim().strip_prefix(prefix) {
                    let num = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .replace(',', "");
                    if let Ok(n) = num.parse::<u64>() {
                        return Some(n);
                    }
                }
            }
        }
        None
    }
}

/// Remove Minecraft §-prefixed color/format codes from a string
fn remove_mc_colors(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '§' {
            chars.next(); // skip the code character
        } else {
            result.push(c);
        }
    }
    result
}

/// Get the display name of an item slot as a plain string (no color codes).
/// Checks `minecraft:custom_name` first (custom-named items), then falls back
/// to `minecraft:item_name` (base item name override used by some Hypixel GUI items).
fn get_item_display_name_from_slot(item: &azalea_inventory::ItemStack) -> Option<String> {
    if let Some(item_data) = item.as_present() {
        if let Ok(value) = serde_json::to_value(item_data) {
            let components = value.get("components");
            // Try minecraft:custom_name first, then minecraft:item_name as fallback
            let name_val = components
                .and_then(|c| c.get("minecraft:custom_name"))
                .or_else(|| components.and_then(|c| c.get("minecraft:item_name")));
            if let Some(name_val) = name_val {
                let raw = if name_val.is_string() {
                    name_val.as_str().unwrap_or("").to_string()
                } else {
                    name_val.to_string()
                };
                // The name may be a JSON chat component string like {"text":"..."}
                let plain = if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    extract_text_from_chat_component(&json_val)
                } else {
                    remove_mc_colors(&raw)
                };
                return Some(plain);
            }
        } else {
            // Full item_data serialization failed (e.g., enchantment HashMap keys).
            // Fall back to direct component access for the display name.
            use azalea_inventory::components::CustomName;
            if let Some(cn) = item_data.component_patch.get::<CustomName>() {
                if let Ok(cn_val) = serde_json::to_value(cn) {
                    let plain = extract_text_from_chat_component(&cn_val);
                    if !plain.is_empty() {
                        return Some(plain);
                    }
                }
            }
        }
    }
    None
}

/// Get the display name of an item slot preserving §-color codes for rarity display.
/// Same logic as `get_item_display_name_from_slot` but uses `extract_text_with_colors`
/// so the web panel can render the name in the item's rarity color.
fn get_item_display_name_with_colors_from_slot(
    item: &azalea_inventory::ItemStack,
) -> Option<String> {
    if let Some(item_data) = item.as_present() {
        if let Ok(value) = serde_json::to_value(item_data) {
            let components = value.get("components");
            let name_val = components
                .and_then(|c| c.get("minecraft:custom_name"))
                .or_else(|| components.and_then(|c| c.get("minecraft:item_name")));
            if let Some(name_val) = name_val {
                let raw = if name_val.is_string() {
                    name_val.as_str().unwrap_or("").to_string()
                } else {
                    name_val.to_string()
                };
                let colored = if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(&raw)
                {
                    extract_text_with_colors(&json_val)
                } else {
                    raw
                };
                return Some(colored);
            }
        } else {
            use azalea_inventory::components::CustomName;
            if let Some(cn) = item_data.component_patch.get::<CustomName>() {
                if let Ok(cn_val) = serde_json::to_value(cn) {
                    let colored = extract_text_with_colors(&cn_val);
                    if !colored.is_empty() {
                        return Some(colored);
                    }
                }
            }
        }
    }
    None
}

/// Recursively extract plain text from an Azalea/Minecraft chat component
fn extract_text_from_chat_component(val: &serde_json::Value) -> String {
    let mut result = String::new();
    if let Some(text) = val.get("text").and_then(|v| v.as_str()) {
        result.push_str(text);
    }
    if let Some(extra) = val.get("extra").and_then(|v| v.as_array()) {
        for part in extra {
            result.push_str(&extract_text_from_chat_component(part));
        }
    }
    remove_mc_colors(&result)
}

/// Recursively extract text from a Minecraft chat component, preserving §-color codes.
/// Converts JSON `"color"` fields back to § codes so the web UI can render them.
fn extract_text_with_colors(val: &serde_json::Value) -> String {
    let mut result = String::new();
    // Emit color/format codes from the component's properties
    if let Some(color) = val.get("color").and_then(|v| v.as_str()) {
        let code = match color {
            "black" => Some('0'),
            "dark_blue" => Some('1'),
            "dark_green" => Some('2'),
            "dark_aqua" => Some('3'),
            "dark_red" => Some('4'),
            "dark_purple" => Some('5'),
            "gold" => Some('6'),
            "gray" => Some('7'),
            "dark_gray" => Some('8'),
            "blue" => Some('9'),
            "green" => Some('a'),
            "aqua" => Some('b'),
            "red" => Some('c'),
            "light_purple" => Some('d'),
            "yellow" => Some('e'),
            "white" => Some('f'),
            _ => None,
        };
        if let Some(c) = code {
            result.push('§');
            result.push(c);
        }
    }
    if val.get("bold").and_then(|v| v.as_bool()) == Some(true) {
        result.push_str("§l");
    }
    if val.get("italic").and_then(|v| v.as_bool()) == Some(true) {
        result.push_str("§o");
    }
    if val.get("underlined").and_then(|v| v.as_bool()) == Some(true) {
        result.push_str("§n");
    }
    if val.get("strikethrough").and_then(|v| v.as_bool()) == Some(true) {
        result.push_str("§m");
    }
    if val.get("obfuscated").and_then(|v| v.as_bool()) == Some(true) {
        result.push_str("§k");
    }
    if let Some(text) = val.get("text").and_then(|v| v.as_str()) {
        result.push_str(text);
    }
    if let Some(extra) = val.get("extra").and_then(|v| v.as_array()) {
        for part in extra {
            result.push_str(&extract_text_with_colors(part));
        }
    }
    result
}

/// Read the raw `minecraft:lore` array directly from an item's Lore component.
///
/// This deliberately avoids `serde_json::to_value(item_data)` on the whole stack:
/// that fails for enchanted items (their `HashMap<Enchantment, i32>` has non-string
/// map keys), which previously made lore come back empty even though the item's own
/// `Lore` component serialises fine. Reading the component directly is robust and
/// keeps the top-level `lore` consistent with the `nbt.minecraft:lore` we emit.
fn lore_component_array(item: &azalea_inventory::ItemStack) -> Vec<serde_json::Value> {
    use azalea_inventory::components::Lore;
    if let Some(item_data) = item.as_present() {
        if let Some(lore) = item_data.component_patch.get::<Lore>() {
            if let Ok(val) = serde_json::to_value(lore) {
                // Depending on the azalea version the Lore component serialises either
                // as a bare array of text components or as `{ "lines": [...] }`.
                if let Some(arr) = val.as_array() {
                    return arr.clone();
                }
                if let Some(arr) = val.get("lines").and_then(|l| l.as_array()) {
                    return arr.clone();
                }
            }
        }
    }
    Vec::new()
}

/// Get lore lines from an item slot as plain strings (no color codes)
fn get_item_lore_from_slot(item: &azalea_inventory::ItemStack) -> Vec<String> {
    let mut lore_lines = Vec::new();
    for entry in lore_component_array(item) {
        let raw = if entry.is_string() {
            entry.as_str().unwrap_or("").to_string()
        } else {
            entry.to_string()
        };
        let plain = if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(&raw) {
            extract_text_from_chat_component(&json_val)
        } else {
            remove_mc_colors(&raw)
        };
        lore_lines.push(plain);
    }
    lore_lines
}

/// Get lore lines from an item slot preserving Minecraft §-color codes.
/// Used by the web panel to render colorful lore tooltips.
fn get_item_lore_with_colors_from_slot(item: &azalea_inventory::ItemStack) -> Vec<String> {
    let mut lore_lines = Vec::new();
    for entry in lore_component_array(item) {
        let raw = if entry.is_string() {
            entry.as_str().unwrap_or("").to_string()
        } else {
            entry.to_string()
        };
        let colored = if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(&raw) {
            extract_text_with_colors(&json_val)
        } else {
            raw
        };
        lore_lines.push(colored);
    }
    lore_lines
}

/// Format a f64 price with commas for bazaar sign input.
/// Uses integer arithmetic (tenths) to avoid floating-point subtraction issues.
/// Commas are inserted into the integer part: 7500000.0 → "7,500,000",
/// 2040950.5 → "2,040,950.5".
fn format_price_for_sign(price: f64) -> String {
    // Work in tenths-of-a-coin as an integer to avoid floating-point precision
    // issues when splitting integer and fractional parts of large prices.
    let tenths = (price * 10.0).round() as i64;
    let int_part = tenths / 10;
    let frac_digit = (tenths % 10).unsigned_abs();

    let int_str = format_with_commas(int_part);
    if frac_digit == 0 {
        int_str
    } else {
        format!("{}.{}", int_str, frac_digit)
    }
}

/// Insert commas as thousands separators into an integer.
/// Handles negative numbers correctly: -1234567 → "-1,234,567".
fn format_with_commas(n: i64) -> String {
    let is_negative = n < 0;
    let s = n.unsigned_abs().to_string();
    let mut result = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(ch);
    }
    if is_negative {
        result.insert(0, '-');
    }
    result
}

/// Normalize a string for fuzzy item-name matching: lowercase, strip Minecraft
/// color codes, replace hyphens/underscores with spaces, remove common decorative
/// Unicode symbols, and collapse consecutive whitespace.
fn normalize_for_matching(s: &str) -> String {
    remove_mc_colors(s)
        .to_lowercase()
        .replace(['-', '_'], " ")
        .replace(['☘', '☂', '✪', '◆', '❤'], "")
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ")
}

fn find_slot_by_name(slots: &[azalea_inventory::ItemStack], name: &str) -> Option<usize> {
    let name_lower = name.to_lowercase();

    // Phase 1: fast-path — original exact `contains` check (case-insensitive).
    for (i, item) in slots.iter().enumerate() {
        if let Some(display) = get_item_display_name_from_slot(item) {
            if display.to_lowercase().contains(&name_lower) {
                return Some(i);
            }
        }
    }

    // Phase 2: normalized `contains` — strips hyphens, underscores, decorative
    // symbols and MC color codes so e.g. "turbo wheat v" matches "Turbo-Wheat V".
    let name_norm = normalize_for_matching(name);
    for (i, item) in slots.iter().enumerate() {
        if let Some(display) = get_item_display_name_from_slot(item) {
            if normalize_for_matching(&display).contains(&name_norm) {
                return Some(i);
            }
        }
    }

    // Phase 3: token-based — every whitespace-delimited token of the search term
    // must appear somewhere in the (normalized) slot display name.  This handles
    // cases where the slot name has extra words, e.g. "Turbo-Wheat Hoe V" still
    // matches a search for "turbo wheat v".
    let tokens: Vec<&str> = name_norm.split_whitespace().collect();
    if tokens.len() > 1 {
        for (i, item) in slots.iter().enumerate() {
            if let Some(display) = get_item_display_name_from_slot(item) {
                let display_norm = normalize_for_matching(&display);
                if tokens.iter().all(|tok| display_norm.contains(tok)) {
                    return Some(i);
                }
            }
        }
    }

    None
}

/// Like [`find_slot_by_name`] but restricted to the player-inventory portion of
/// an open container (`inv_start`..end) and to non-empty slots.
///
/// The auction "select item" flow uses this for its name fallback so it can only
/// ever resolve to a real item the player is holding — never a GUI/display slot
/// (clicking one to "sell" a non-item is an impossible action Watchdog flags),
/// and never an empty slot. Returns the absolute slot index.
fn find_inventory_slot_by_name(
    slots: &[azalea_inventory::ItemStack],
    inv_start: usize,
    name: &str,
) -> Option<usize> {
    if inv_start >= slots.len() {
        return None;
    }
    let name_lower = name.to_lowercase();
    let name_norm = normalize_for_matching(name);
    let tokens: Vec<&str> = name_norm.split_whitespace().collect();
    // Phase 0: exact contains; 1: normalized contains; 2: all-tokens-present.
    for phase in 0..3u8 {
        for (i, slot) in slots.iter().enumerate().skip(inv_start) {
            if slot.is_empty() {
                continue;
            }
            let display = match get_item_display_name_from_slot(slot) {
                Some(d) => d,
                None => continue,
            };
            let hit = match phase {
                0 => display.to_lowercase().contains(&name_lower),
                1 => normalize_for_matching(&display).contains(&name_norm),
                _ => {
                    tokens.len() > 1 && {
                        let dn = normalize_for_matching(&display);
                        tokens.iter().all(|t| dn.contains(t))
                    }
                }
            };
            if hit {
                return Some(i);
            }
        }
    }
    None
}

fn lore_contains_phrase(lore: &[String], needle: &str) -> bool {
    let needle_lower = needle.to_lowercase();
    lore.iter().any(|line| {
        remove_mc_colors(line)
            .to_lowercase()
            .contains(&needle_lower)
    })
}

fn find_slot_by_lore_contains(
    slots: &[azalea_inventory::ItemStack],
    needle: &str,
) -> Option<usize> {
    slots.iter().enumerate().find_map(|(i, item)| {
        let lore = get_item_lore_from_slot(item);
        lore_contains_phrase(&lore, needle).then_some(i)
    })
}

/// Parse the remaining grace-period time in seconds from the bed item displayed in
/// slot 31 of the BIN Auction View.  Hypixel typically shows the time in the item's
/// lore as a "M:SS" or "MM:SS" pattern (e.g. "0:45", "1:00").
/// Returns `None` if no time can be extracted.
fn parse_bed_remaining_secs(item: &azalea_inventory::ItemStack) -> Option<u64> {
    let name = get_item_display_name_from_slot(item).unwrap_or_default();
    let lore = get_item_lore_from_slot(item);
    let all_text = std::iter::once(name)
        .chain(lore)
        .collect::<Vec<_>>()
        .join(" ");
    parse_bed_remaining_secs_from_text(&all_text)
}

fn parse_bed_remaining_secs_from_text(all_text: &str) -> Option<u64> {
    // Match "M:SS" or "MM:SS" — the first such pattern is the time remaining
    let mut chars = all_text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            let mut minutes = String::from(c);
            while chars.peek().map(|x| x.is_ascii_digit()).unwrap_or(false) {
                minutes.push(chars.next().unwrap());
            }
            if chars.next() == Some(':') {
                let mut secs = String::new();
                for _ in 0..2 {
                    if let Some(d) = chars.next() {
                        if d.is_ascii_digit() {
                            secs.push(d);
                        } else {
                            break;
                        }
                    }
                }
                if secs.len() == 2 {
                    if let (Ok(m), Ok(s)) = (minutes.parse::<u64>(), secs.parse::<u64>()) {
                        if s < 60 {
                            return Some(m * 60 + s);
                        }
                    }
                }
            }
        }
    }
    // Match textual variants like "1m 5s"
    if let Ok(minute_second_re) =
        regex::Regex::new(r"(?i)\b(\d+)\s*m(?:in(?:ute)?s?)?\s*(\d+)\s*s(?:ec(?:ond)?s?)?\b")
    {
        if let Some(caps) = minute_second_re.captures(all_text) {
            if let (Some(m), Some(s)) = (caps.get(1), caps.get(2)) {
                if let (Ok(m), Ok(s)) = (m.as_str().parse::<u64>(), s.as_str().parse::<u64>()) {
                    if s < 60 {
                        return Some(m * 60 + s);
                    }
                }
            }
        }
    }
    // Match seconds-only variants like "59s" / "59 sec"
    if let Ok(second_only_re) = regex::Regex::new(r"(?i)\b(\d+)\s*s(?:ec(?:ond)?s?)?\b") {
        if let Some(caps) = second_only_re.captures(all_text) {
            if let Some(s) = caps.get(1) {
                if let Ok(s) = s.as_str().parse::<u64>() {
                    return Some(s);
                }
            }
        }
    }
    None
}

/// Check if a lowercased string contains "ended" as a standalone word
/// (e.g. "auction ended") but NOT as a suffix of another word (e.g.
/// "recommended", "mended", "befriended").  Uses a regex word boundary.
fn contains_word_ended(text: &str) -> bool {
    static RE: Lazy<regex::Regex> = Lazy::new(|| regex::Regex::new(r"\bended\b").unwrap());
    RE.is_match(text)
}

/// Returns true if the item is a claimable (sold/ended/expired) auction slot.
fn is_claimable_auction_slot(item: &azalea_inventory::ItemStack) -> bool {
    is_claimable_auction_lore(&get_item_lore_from_slot(item))
}

/// Claimable-auction check on plain lore lines.
///
/// A finished auction's `Status:` line decides: a BIN keeps its
/// "Buy it now: N coins" line after it sold or expired ("Status: Sold!",
/// "Status: Expired!"), so the active-auction indicators below must not veto
/// it. They did, and expired or sold BINs were never claimed. Without a status
/// line this matches TypeScript ingameMessageHandler claimableIndicators /
/// activeIndicators.
fn is_claimable_auction_lore(lore: &[String]) -> bool {
    if lore.is_empty() {
        return false;
    }
    let combined = lore.join("\n").to_lowercase();
    let finished_status = combined.lines().any(|line| {
        line.trim().strip_prefix("status:").is_some_and(|status| {
            status.contains("sold") || status.contains("expired") || contains_word_ended(status)
        })
    });
    if finished_status {
        return true;
    }
    // Must have at least one claimable indicator (from TypeScript claimableIndicators)
    let has_claimable = combined.contains("sold!")
        || contains_word_ended(&combined)
        || combined.contains("expired")
        || combined.contains("click to claim")
        || combined.contains("claim your");
    // Must NOT have active-auction indicators (from TypeScript activeIndicators)
    let is_active = combined.contains("ends in")
        || combined.contains("buy it now")
        || combined.contains("starting bid");
    has_claimable && !is_active
}

/// Whether a claimable "Manage Auctions" slot was listed by *this* account.
///
/// Only consulted when `only_claim_own_auctions` is on. Anything we cannot
/// positively attribute is left for its owner — see [`crate::auction_ownership`]
/// for why an undecidable slot is skipped rather than claimed.
fn claim_slot_is_ours(item: &azalea_inventory::ItemStack, slot: usize) -> bool {
    use crate::auction_ownership::{ownership_of, Ownership};
    let Some(display_name) = get_item_display_name_from_slot(item) else {
        return false;
    };
    let price = extract_price_from_lore(&get_item_lore_from_slot(item));
    match ownership_of(&display_name, price) {
        Ownership::Ours => true,
        Ownership::Foreign => {
            debug!(
                "[ClaimSold] Slot {} ('{}') is not one of ours — leaving it for the co-op",
                slot,
                remove_mc_colors(&display_name)
            );
            false
        }
        Ownership::Unknown => {
            warn!(
                "[ClaimSold] Cannot tell whether slot {} ('{}') is ours — skipping it. \
                 No listing history yet and no auctions returned for this account; \
                 it will resolve once the bot lists something or the API answers.",
                slot,
                remove_mc_colors(&display_name)
            );
            false
        }
    }
}

fn is_my_auctions_window_title(window_title: &str) -> bool {
    window_title.contains("Manage Auctions") || window_title.contains("My Auctions")
}

/// Calculate the number of "window-content" slots (excluding the 36 player
/// inventory slots appended at the bottom).  Capped at 54 (max chest size).
fn window_content_slot_count(total_slots: usize) -> usize {
    total_slots.saturating_sub(36).min(54)
}

fn is_bazaar_orders_window_title(window_title: &str) -> bool {
    let lower = window_title.to_lowercase();
    lower.contains("manage orders")
        || lower.contains("your orders")
        || lower.contains("bazaar orders")
}

fn starts_with_phrase_delimited(text: &str, phrase: &str) -> bool {
    if !text.starts_with(phrase) {
        return false;
    }
    match text[phrase.len()..].chars().next() {
        None => true,
        Some(c) => !c.is_ascii_alphanumeric(),
    }
}

fn is_bazaar_order_entry_name(name: &str) -> bool {
    let lower = name.trim_start().to_lowercase();
    if starts_with_phrase_delimited(&lower, "buy order") {
        return true;
    }
    if starts_with_phrase_delimited(&lower, "sell offer") {
        return true;
    }
    // Legacy order-list entries are usually "BUY <item>" / "SELL <item>".
    // Avoid matching malformed "buy orderX"/"sell offerY" labels.
    if lower.starts_with("buy ") && !lower.starts_with("buy order") {
        return true;
    }
    if lower.starts_with("sell ") && !lower.starts_with("sell offer") {
        return true;
    }
    false
}

fn normalize_bazaar_order_text(text: &str) -> String {
    remove_mc_colors(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Parse a "[Bazaar] Your Buy Order/Sell Offer for X was filled!" notification.
/// Returns `(item_name, is_buy_order)` or `None` if the message doesn't match.
fn parse_bazaar_filled_notification(message: &str) -> Option<(String, bool)> {
    if !message.contains("[Bazaar]") || !message.contains("was filled") {
        return None;
    }
    let is_buy = message.contains("Buy Order");
    let is_sell = message.contains("Sell Offer");
    if !is_buy && !is_sell {
        return None;
    }
    let prefix = if is_buy {
        "Buy Order for "
    } else {
        "Sell Offer for "
    };
    let item_name = message
        .split(prefix)
        .nth(1)
        .and_then(|s| s.split(" was filled").next())
        .unwrap_or("")
        .trim()
        .to_string();
    if item_name.is_empty() {
        return None;
    }
    Some((item_name, is_buy))
}

/// Extract the clean item name from a ManageOrders order slot display name.
/// For enchanted books (and other items where the display name is generic),
/// prefers the lore-based identity which contains the specific enchantment
/// name (e.g. "Blast Protection VII" instead of "Enchanted Book").
/// Falls back to stripping the BUY/SELL prefix from the display name.
fn clean_order_item_name(order_name: &str, order_identity: &Option<(bool, String)>) -> String {
    let stripped = remove_mc_colors(order_name).trim().to_string();

    // Check if the display name is generic (e.g. "SELL Enchanted Book" or "BUY Enchanted Book").
    // When the lore-based identity has a *different* item name, prefer it.
    if let Some((_, ref lore_item)) = order_identity {
        // Strip the order prefix from display name for comparison.
        // These prefixes are lowercase because we compare against a lowercased
        // copy of the display name (different from the case-preserved prefixes
        // used below for the display name extraction path).
        let display_item = {
            let lower = stripped.to_lowercase();
            let mut found = String::new();
            for prefix in ["buy order: ", "sell offer: ", "buy ", "sell "] {
                if let Some(rest) = lower.strip_prefix(prefix) {
                    found = rest.trim().to_string();
                    break;
                }
            }
            found
        };
        let lore_lower = lore_item.to_lowercase();
        // If lore identity differs from display name, use lore (it's more specific).
        // e.g. display="enchanted book", lore="blast protection vii"
        if !display_item.is_empty() && !lore_lower.is_empty() && display_item != lore_lower {
            return crate::utils::to_title_case(lore_item);
        }
    }

    // First try stripping prefix from the ORIGINAL display name (preserves case)
    for prefix in ["BUY ", "SELL ", "Buy Order: ", "Sell Offer: "] {
        if let Some(rest) = stripped.strip_prefix(prefix) {
            let rest = rest.trim();
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    // Case-insensitive fallback for unexpected prefix casing
    let lower = stripped.to_lowercase();
    for prefix in ["buy order: ", "sell offer: ", "buy ", "sell "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if !rest.is_empty() {
                // Apply title case to recover proper display name
                return crate::utils::to_title_case(rest.trim());
            }
        }
    }
    // Last resort: use identity (lowercased) with title case
    if let Some((_, item)) = order_identity {
        return crate::utils::to_title_case(item);
    }
    stripped
}

fn parse_bazaar_order_identity_from_name(name: &str) -> Option<(bool, String)> {
    let normalized = normalize_bazaar_order_text(name);
    if let Some(item) = normalized.strip_prefix("buy order: ") {
        return Some((true, item.trim().to_string()));
    }
    if let Some(item) = normalized.strip_prefix("sell offer: ") {
        return Some((false, item.trim().to_string()));
    }
    if let Some(item) = normalized.strip_prefix("buy ") {
        if !item.starts_with("order") {
            return Some((true, item.trim().to_string()));
        }
    }
    if let Some(item) = normalized.strip_prefix("sell ") {
        if !item.starts_with("offer") {
            return Some((false, item.trim().to_string()));
        }
    }
    None
}

fn parse_bazaar_order_identity_from_lore(lore: &[String]) -> Option<(bool, String)> {
    let mut side: Option<bool> = None;
    let mut item_name: Option<String> = None;

    for line in lore {
        let clean = normalize_bazaar_order_text(line);
        if side.is_none() {
            if clean.contains("buy order") {
                side = Some(true);
            } else if clean.contains("sell offer") {
                side = Some(false);
            }
        }
        if item_name.is_none() {
            for prefix in ["item:", "product:", "commodity:"] {
                if let Some(rest) = clean.strip_prefix(prefix) {
                    let candidate = rest.trim();
                    if !candidate.is_empty() {
                        item_name = Some(candidate.to_string());
                        break;
                    }
                }
            }
        }
    }

    match (side, item_name) {
        (Some(is_buy), Some(item)) => Some((is_buy, item)),
        _ => None,
    }
}

fn is_buy_bazaar_order_name(name: &str) -> bool {
    let lower = name.trim_start().to_lowercase();
    starts_with_phrase_delimited(&lower, "buy order") || lower.starts_with("buy ")
}

fn parse_bazaar_order_identity(name: &str, lore: &[String]) -> Option<(bool, String)> {
    // Prefer lore-based identity when available — it contains the *specific*
    // item name (e.g. "Blast Protection VII") while the display name may be
    // generic (e.g. "Enchanted Book").  Fall back to name-based parsing when
    // the lore has no identity data.
    parse_bazaar_order_identity_from_lore(lore)
        .or_else(|| parse_bazaar_order_identity_from_name(name))
}

fn should_treat_as_bazaar_order_slot(name: &str, identity: Option<&(bool, String)>) -> bool {
    is_bazaar_order_entry_name(name) || identity.is_some()
}

/// Returns `true` when the order lore indicates items/coins are ready to collect.
///
/// Hypixel shows "Filled: X/Y 100%!" for fully filled orders and includes
/// "Click to claim!" or "items to claim" in the tooltip.  Partially filled
/// orders also show "items to claim" even though they are not 100%.
///
/// We intentionally check for *any* claimable indicator so that both fully
/// and partially filled orders are considered for collection.
fn is_order_claimable_from_lore(lore: &[String]) -> bool {
    for line in lore {
        let clean = remove_mc_colors(line).to_lowercase();
        // "Filled: 64/64 100%!" — fully filled
        if clean.contains("100%") {
            return true;
        }
        // "Click to claim!" — present on fully filled orders
        if clean.contains("click to claim") {
            return true;
        }
        // "You have X items to claim!" — present on filled buy orders
        if clean.contains("to claim") {
            return true;
        }
    }
    false
}

/// Parse the filled amount from Hypixel's order lore.
///
/// Lore lines contain `"Filled: X/Y Z%"` (e.g. `"Filled: 32/64 50%"`).
/// Returns `Some((filled, total))` when found.  Used to determine the actual
/// quantity claimed (not the original order amount) so buy-cost recording and
/// profit calculations are accurate for partial fills.
fn parse_filled_amount_from_lore(lore: &[String]) -> Option<(u64, u64)> {
    for line in lore {
        let clean = remove_mc_colors(line);
        // Expected format: "Filled: 32/64 50%"
        // After lowercasing: "filled: 32/64 50%"
        let lower = clean.to_lowercase();
        if let Some(idx) = lower.find("filled:") {
            // Extract the part after "filled:" — e.g. " 32/64 50%"
            let after = &clean[idx + "filled:".len()..].trim_start();
            // Split at '/' to get filled and total
            if let Some(slash_pos) = after.find('/') {
                let filled_str = after[..slash_pos].replace(',', "");
                let rest = &after[slash_pos + 1..];
                // Total ends at the next space or end of string
                let total_str = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .replace(',', "");
                if let (Ok(filled), Ok(total)) =
                    (filled_str.parse::<u64>(), total_str.parse::<u64>())
                {
                    return Some((filled, total));
                }
            }
        }
    }
    None
}

/// Parse the total order amount from Hypixel's order lore.
///
/// Lore lines contain `"Order amount: 64x"` (e.g. `"Order amount: 2,560x"`).
/// Returns the total amount when found.
fn parse_order_amount_from_lore(lore: &[String]) -> Option<u64> {
    for line in lore {
        let clean = remove_mc_colors(line);
        let lower = clean.to_lowercase();
        if let Some(idx) = lower.find("order amount:") {
            let after = &clean[idx + "order amount:".len()..].trim_start();
            // Strip trailing 'x' and commas, e.g. "2,560x" → "2560"
            let num_str: String = after
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == ',')
                .collect::<String>()
                .replace(',', "");
            if let Ok(amount) = num_str.parse::<u64>() {
                return Some(amount);
            }
        }
    }
    // Fallback: try to extract the total from the Filled line (X/Y → Y)
    parse_filled_amount_from_lore(lore).map(|(_, total)| total)
}

/// Parse the price per unit from Hypixel's order lore.
///
/// Lore lines contain `"Price per unit: 1,958.0 coins"`.
/// Returns the price when found.
fn parse_unit_price_from_lore(lore: &[String]) -> Option<f64> {
    for line in lore {
        let clean = remove_mc_colors(line);
        let lower = clean.to_lowercase();
        if let Some(idx) = lower.find("price per unit:") {
            let after = &clean[idx + "price per unit:".len()..].trim_start();
            let num_str: String = after
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == ',' || *c == '.')
                .collect::<String>()
                .replace(',', "");
            if let Ok(price) = num_str.parse::<f64>() {
                return Some(price);
            }
        }
    }
    None
}

/// Returns true when Hypixel chat indicates the purchase flow is terminally invalid
/// and should be aborted immediately instead of waiting for the GUI watchdog timeout.
fn is_terminal_purchase_failure_message(message: &str) -> bool {
    message.contains("You didn't participate in this auction!")
        || message.contains("This auction wasn't found!")
        || message.contains("The auction wasn't found!")
        || message.contains("This auction has expired!")
        || message.contains("You cannot view this auction!")
        || message.contains("You cannot afford this auction!")
        || message.contains("don't have the space required to claim")
        || message.contains("Your inventory is full!")
}

/// Handle events from the Azalea client
async fn event_handler(bot: Client, event: Event, state: BotClientState) -> Result<()> {
    // Spawn the dedicated command processor on the first event_handler call.
    // This replaces the opportunistic try_recv() drain: commands are now
    // processed as soon as they arrive, eliminating jitter from waiting for
    // the next Azalea event.
    if !state.command_processor_started.swap(true, Ordering::AcqRel) {
        let command_bot = bot.clone();
        let command_state = state.clone();
        tokio::spawn(async move {
            command_processor(command_bot, command_state).await;
        });
    }

    // While an intentional disconnect (humanization rest break) is in effect,
    // stay offline: re-disable auto-reconnect and drop the connection on every
    // event — including the Login fired by any reconnect attempt — so the bot
    // cannot silently rejoin and resume flipping mid-break. Reset by the
    // post-break process restart.
    if state.disconnect_requested.load(Ordering::Acquire) {
        enforce_offline(&bot);
        return Ok(());
    }

    match event {
        Event::Login => {
            info!("Bot logged in successfully");

            // No client_information here. The configuration phase already sent
            // vanilla's options (`plugins/join.rs`), and a vanilla client only
            // sends it again from `Options.save()` when a value changed, so a
            // resend right after login is a packet no vanilla client sends.

            if state.event_tx.send(BotEvent::Login).is_err() {
                debug!("Failed to send Login event - receiver dropped");
            }

            // Reset startup flags on (re)login so the startup sequence runs again.
            // Keep state at GracePeriod (allows commands), matching TypeScript where
            // 'gracePeriod' does NOT block flips – only 'startup' does.
            *state.joined_skyblock.write() = false;
            *state.teleported_to_island.write() = false;
            *state.skyblock_join_time.write() = None;

            // IMPORTANT: reset startup_in_progress so that if the bot disconnected
            // mid-startup (while the flag was true), the new session's startup
            // workflow is not silently skipped.  Without this reset,
            // run_startup_workflow() would see the stale `true` value, bail out
            // immediately, and leave the flag permanently set — causing every
            // non-startup command (BazaarBuyOrder, ManageOrders, …) to be dropped
            // by the main.rs command-processor guard indefinitely.
            state.startup_in_progress.store(false, Ordering::Relaxed);

            // Reset the cancel-failure tracker on login so previously-stuck
            // orders get a fresh set of retry attempts after reconnect.
            state.order_cancel_failures.write().clear();

            // Keep GracePeriod state – allows commands/flips just like TypeScript.
            // Do NOT set to Startup here; Startup is reserved for an active startup workflow.
            *state.bot_state.write() = BotState::GracePeriod;

            // Spawn a last-resort startup-completion watchdog. The normal
            // paths (SkyBlock join chat line, or the join-timeout timer from
            // Event::Init) almost always claim the transition first. On
            // proxied/high-latency links the SkyBlock switch legitimately
            // takes longer than the old fixed 30s — and forcing early ran
            // /sbmenu and /ah while the bot was still in the lobby, which is
            // exactly the "Command CheckCookie timed out after 60s" /
            // "Command ClaimSoldItem timed out after 60s" failure. Poll
            // instead of assuming, and only force when nothing claimed it.
            {
                let state_wd = state.clone();
                let teleported_wd = state.teleported_to_island.clone();
                let joined_wd = state.joined_skyblock.clone();
                let bot_wd = bot.clone();
                tokio::spawn(async move {
                    const WATCHDOG_SECS: u64 = 90;
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(WATCHDOG_SECS);
                    while std::time::Instant::now() < deadline {
                        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                        if *teleported_wd.read() {
                            return; // normal path already ran the startup flow
                        }
                    }
                    // Read BEFORE claiming: the claim marks joined=true, so
                    // afterwards this can no longer tell whether the SkyBlock
                    // switch ever confirmed.
                    let was_joined = *joined_wd.read();
                    if !claim_startup_transition(&state_wd) {
                        return;
                    }
                    warn!(
                        "[Startup] {}s watchdog: forcing startup completion",
                        WATCHDOG_SECS
                    );
                    if !was_joined {
                        // Retry the SkyBlock switch and give the world a real
                        // chance to load (proxied links can take tens of
                        // seconds) instead of the old fixed 7s.
                        send_chat_command(&bot_wd, "/play sb");
                        tokio::time::sleep(tokio::time::Duration::from_secs(20)).await;
                    }
                    spawn_startup_after_teleport(bot_wd, &state_wd);
                });
            }

            // Spawn the per-login loop: the configuration-stall watchdog and,
            // only while ping-adaptive bed timing is on, the live-RTT ping.
            // Vanilla sends a game ping_request only while the F3 network charts
            // are open, and then every tick. One every 3 s is a rhythm no
            // vanilla client makes, so it is off unless the operator opted in.
            {
                let my_gen = PINGER_GEN.fetch_add(1, Ordering::AcqRel) + 1;
                let bot_ping = bot.clone();
                tokio::spawn(async move {
                    // Let the connection settle into the play state first.
                    tokio::time::sleep(tokio::time::Duration::from_secs(15)).await;
                    let mut watchdog = ConfigStallWatchdog::default();
                    while PINGER_GEN.load(Ordering::Acquire) == my_gen {
                        let now = std::time::Instant::now();
                        match watchdog.observe(connection_state(&bot_ping), now) {
                            ConfigStall::InGame => {
                                if crate::hypixel_ping::adaptive_bed_enabled() {
                                    send_ping_request(&bot_ping);
                                } else {
                                    // A figure nothing refreshes must not steer
                                    // bed timing once adaptive timing is back on.
                                    crate::hypixel_ping::clear_live_ping();
                                }
                            }
                            ConfigStall::Waiting => {}
                            ConfigStall::Stuck(stuck_for) => {
                                error!(
                                    "[ConfigWatchdog] Connection stuck in the configuration phase for {}s (Hypixel never sent finish_configuration). Restarting for a fresh login.",
                                    stuck_for.as_secs()
                                );
                                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                                crate::utils::process::restart_process();
                            }
                        }
                        tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;
                    }
                });
            }
        }

        Event::Init => {
            info!("Bot initialized and spawned in world");
            if state.event_tx.send(BotEvent::Spawn).is_err() {
                debug!("Failed to send Spawn event - receiver dropped");
            }

            // Check if we've already joined SkyBlock
            let joined_skyblock = *state.joined_skyblock.read();

            if !joined_skyblock {
                // First spawn -- we're in the lobby, join SkyBlock
                info!("Joining Hypixel SkyBlock...");

                // Spawn a task to send the command after delay (non-blocking)
                let bot_clone = bot.clone();
                let skyblock_join_time = state.skyblock_join_time.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_secs(LOBBY_COMMAND_DELAY_SECS))
                        .await;
                    send_chat_command(&bot_clone, "/play sb");
                });

                // Set the join time for timeout tracking
                *skyblock_join_time.write() = Some(tokio::time::Instant::now());

                // The join deadline used to be evaluated only inside the chat
                // handler, so it fired only if SOME chat message happened to
                // arrive after it. On a quiet or proxied link that meant
                // nothing ran at all and only the blunt watchdog recovered.
                // Run the deadline on a real timer so the startup flow is
                // guaranteed to start even with zero chat traffic.
                {
                    let state_timer = state.clone();
                    let bot_timer = bot.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(tokio::time::Duration::from_secs(
                            SKYBLOCK_JOIN_TIMEOUT_SECS,
                        ))
                        .await;
                        if !claim_startup_transition(&state_timer) {
                            return; // chat detection already ran the flow
                        }
                        info!("Timeout waiting for SkyBlock confirmation - attempting to teleport to island anyway...");
                        spawn_startup_after_teleport(bot_timer, &state_timer);
                    });
                }
            }
            // Note: startup-completion watchdog is spawned from Event::Login,
            // which fires reliably after the bot is authenticated and in the game.
        }

        Event::Chat(chat) => {
            // Filter out overlay messages (action bar - e.g., health/defense/mana stats)
            let is_overlay = matches!(chat, ChatPacket::System(ref packet) if packet.overlay);

            if is_overlay {
                // Skip overlay messages - they spam the logs with stats updates
                return Ok(());
            }

            let message = chat.message().to_string();
            state.handlers.handle_chat_message(&message).await;
            // The event carries the styled form so the terminal and web panel show
            // Hypixel's own colors; every consumer already strips `§` codes before
            // matching, and the plain `message` above stays the matching source.
            let styled = crate::logging::formatted_to_legacy(&chat.message());
            if state.event_tx.send(BotEvent::ChatMessage(styled)).is_err() {
                debug!("Failed to send ChatMessage event - receiver dropped");
            }

            // Buffer the message for periodic chatBatch upload to Coflnet.
            // Uses clean text (color codes stripped) matching the Coflnet mod protocol.
            let clean_for_batch =
                crate::bot::handlers::BotEventHandlers::remove_color_codes(&message);
            if !clean_for_batch.trim().is_empty() {
                state.chat_batch_buffer.write().push(clean_for_batch);
            }

            // Detect purchase/sold messages and emit events
            let clean_message =
                crate::bot::handlers::BotEventHandlers::remove_color_codes(&message);

            if clean_message.contains("You purchased") && clean_message.contains("coins!") {
                // "You purchased <item> for <price> coins!"
                if let Some((item_name, price)) = parse_purchased_message(&clean_message) {
                    // Include the buy speed measured from flip received to escrow message
                    let buy_speed_ms = state.last_buy_speed_ms.write().take();
                    // Whether this buy went through bed timing (vs an instant nugget).
                    let via_bed = state.last_buy_via_bed.write().take();
                    // Exact moment the server accepted the purchase (escrow chat),
                    // captured before the later "You purchased" line arrives.
                    let purchased_at_ms = state.last_buy_escrow_at_ms.write().take();
                    // The speed was already logged at escrow (so failed attempts
                    // still show how fast we were); only announce it as a buy now
                    // that Hypixel has confirmed the purchase.
                    if let Some(speed_ms) = buy_speed_ms {
                        let _ = state.event_tx.send(BotEvent::ChatMessage(format!(
                            "§f[§4BAF§f]: §aAuction bought in {}ms",
                            speed_ms
                        )));
                    }
                    // Drill part-out: if enabled and this looks like a drill, strip its
                    // installed parts (Fuel Tank / Drill Engine / Upgrade Module) before
                    // it is listed. The spawned task re-checks the item's NBT and only
                    // proceeds when parts are actually present, so a partless drill is a
                    // no-op. Runs off the event loop; never blocks purchase handling.
                    if REMOVE_DRILL_PARTS.load(Ordering::Relaxed)
                        && item_name.to_lowercase().contains("drill")
                    {
                        tokio::spawn(remove_drill_parts_workflow(
                            bot.clone(),
                            state.clone(),
                            item_name.clone(),
                        ));
                    }
                    let pending_uuid = take_pending_purchase_uuid(&state, &item_name);
                    let chat_uuid = serde_json::to_string(&chat.message())
                        .ok()
                        .as_deref()
                        .and_then(extract_viewauction_uuid)
                        .or_else(|| extract_viewauction_uuid(&clean_message));
                    let _ = state.event_tx.send(BotEvent::ItemPurchased {
                        item_name,
                        price,
                        buy_speed_ms,
                        via_bed,
                        purchased_at_ms,
                        auction_uuid: chat_uuid.or(pending_uuid),
                        purse: state.get_purse(),
                    });
                }
            } else if clean_message.contains("Escrow refunded")
                || clean_message.contains("There was an error with the auction house!")
                || clean_message.contains("AUCTION_EXPIRED_OR_NOT_FOUND")
            {
                // Escrow was rolled back (someone else bought it, or a grace
                // click was rejected). Report the speed we reached escrow at so
                // a lost race still shows whether we were slow, then clear the
                // pending markers so a later purchase can never inherit them.
                let buy_speed_ms = state.last_buy_speed_ms.write().take();
                if let Some(speed_ms) = buy_speed_ms {
                    warn!(
                        "[AH] Purchase failed after escrow: {} (buy speed: {}ms)",
                        clean_message, speed_ms
                    );
                } else {
                    warn!("[AH] Purchase failed after escrow: {}", clean_message);
                }
                state.escrow_seen.store(false, Ordering::Relaxed);
                *state.last_buy_via_bed.write() = None;
                *state.last_buy_escrow_at_ms.write() = None;
                state.bed_timing_active.store(false, Ordering::Relaxed);
                state.skip_click_sent.store(false, Ordering::Relaxed);
                state
                    .grace_period_spam_active
                    .store(false, Ordering::Relaxed);
                let should_close = {
                    let mut bs = state.bot_state.write();
                    if *bs == BotState::Purchasing {
                        *bs = BotState::Idle;
                        true
                    } else {
                        false
                    }
                };
                if should_close {
                    let window_id = *state.last_window_id.read();
                    if window_id > 0 {
                        send_raw_close(&bot, window_id, &state.handlers);
                    }
                    reset_bed_skip_before_purchase();
                    *state.purchase_start_time.write() = None;
                    *state.pending_purchase_at_ms.write() = None;
                    clear_pending_purchases(&state);
                }
            } else if clean_message.contains("Putting coins in escrow") {
                // "Putting coins in escrow..." — purchase accepted by server.
                state.escrow_seen.store(true, Ordering::Relaxed);
                *state.last_buy_escrow_at_ms.write() = Some(chrono::Utc::now().timestamp_millis());
                // Buy speed is measured from when the BIN Auction View opened
                // (act-on-open speed), falling back to the /viewauction send time
                // if the view-open marker is somehow missing.
                let start = state
                    .bin_view_open_time
                    .write()
                    .take()
                    .or_else(|| *state.purchase_start_time.read());
                // Always clear the /viewauction marker too so it doesn't leak.
                *state.purchase_start_time.write() = None;
                // If the bed branch never fired for this purchase, it was an
                // instant gold_nugget buy ("nugget"). Don't overwrite a bed flag.
                {
                    let mut via = state.last_buy_via_bed.write();
                    if via.is_none() {
                        *via = Some(false);
                    }
                }
                if let Some(start) = start {
                    let speed_ms = start.elapsed().as_millis() as u64;
                    *state.last_buy_speed_ms.write() = Some(speed_ms);
                    // Log the attempt speed immediately so a failed escrow still
                    // records whether we were slow. The "bought" chat line waits
                    // for the confirmed "You purchased" message above.
                    info!("[AH] Buy speed (view-open → escrow): {}ms", speed_ms);
                }
            } else if *state.bot_state.read() == BotState::Purchasing
                && is_terminal_purchase_failure_message(&clean_message)
            {
                // Abort immediately on terminal purchase failure messages so we don't keep a
                // stale purchasing window open for 5s and overlap the next queued command.
                // Use write lock for atomic check-and-set to prevent a double-close race
                // with the slot-31 non-buyable handler (both can fire concurrently when
                // e.g. a potato + "You didn't participate" arrive at the same time).
                let should_close = {
                    let mut bs = state.bot_state.write();
                    if *bs == BotState::Purchasing {
                        *bs = BotState::Idle;
                        true
                    } else {
                        false
                    }
                };
                if should_close {
                    let window_id = *state.last_window_id.read();
                    let buy_speed_ms = state.last_buy_speed_ms.write().take();
                    if let Some(speed_ms) = buy_speed_ms {
                        warn!(
                            "[AH] Terminal purchase failure detected: \"{}\" — closing window {} (buy speed: {}ms)",
                            clean_message, window_id, speed_ms
                        );
                    } else {
                        warn!(
                            "[AH] Terminal purchase failure detected: \"{}\" — closing window {}",
                            clean_message, window_id
                        );
                    }
                    if window_id > 0 {
                        send_raw_close(&bot, window_id, &state.handlers);
                    }
                    *state.last_buy_via_bed.write() = None;
                    *state.last_buy_escrow_at_ms.write() = None;
                    state
                        .grace_period_spam_active
                        .store(false, Ordering::Relaxed);
                    state.skip_click_sent.store(false, Ordering::Relaxed);
                    reset_bed_skip_before_purchase();
                    *state.purchase_start_time.write() = None;
                    *state.pending_purchase_at_ms.write() = None;
                    clear_pending_purchases(&state);
                    state.bed_timing_active.store(false, Ordering::Relaxed);
                    // "You cannot view this auction!" means no booster cookie — alert user
                    if clean_message.contains("You cannot view this auction!") {
                        let _ = state.event_tx.send(BotEvent::NoCookieDetected);
                    }
                }
            } else if matches!(
                *state.bot_state.read(),
                BotState::ClaimingSold | BotState::ClaimingPurchased
            ) && (clean_message.contains("This auction wasn't found!")
                || clean_message.contains("The auction wasn't found!")
                || clean_message.contains("This auction has expired!")
                || clean_message.starts_with("Unknown command"))
            {
                // A terminal claim reply means no claim window will open: the
                // auction is already gone ("wasn't found" / "expired" after
                // direct /viewauction), or we are not in SkyBlock and /ah was
                // rejected ("Unknown command"). The window handlers never fire
                // for these, so without this branch the bot sits in
                // ClaimingSold/ClaimingPurchased until the 60s queue timeout,
                // blocking every flip that arrives in that minute. Treat it as
                // done and go idle now.
                let was_claiming = {
                    let mut bs = state.bot_state.write();
                    if matches!(*bs, BotState::ClaimingSold | BotState::ClaimingPurchased) {
                        *bs = BotState::Idle;
                        true
                    } else {
                        false
                    }
                };
                if was_claiming {
                    let reason = if clean_message.starts_with("Unknown command") {
                        "not in SkyBlock (Unknown command) — aborting claim"
                    } else if clean_message.contains("has expired") {
                        "auction expired (already claimed or gone) — aborting claim"
                    } else {
                        "auction not found (already claimed) — treating as done"
                    };
                    info!("[Claim] {} — going idle", reason);
                    let window_id = *state.last_window_id.read();
                    if window_id > 0 {
                        send_raw_close(&bot, window_id, &state.handlers);
                    }
                    state.auction_slot_blocked.store(false, Ordering::Relaxed);
                }
            } else if clean_message.contains("canceled your auction for")
                || clean_message.contains("cancelled your auction for")
            {
                // An auction was cancelled (bot command, manual, or web panel) — a
                // listing slot just freed. Clear the sticky auction-limit flag so
                // queued SellToAuction commands (e.g. /trex sellinv) stop being
                // dropped, and clear any slot-blocked state for good measure. The
                // flag is otherwise only cleared on a SALE, so a cancel left it
                // stuck true and the bot silently refused to list anything.
                if state.auction_at_limit.load(Ordering::Relaxed) {
                    info!("[Auction] Auction cancelled — clearing auction-limit flag (slot freed)");
                    state.auction_at_limit.store(false, Ordering::Relaxed);
                }
                state.auction_slot_blocked.store(false, Ordering::Relaxed);
                // THIS is where a cancellation is actually confirmed. Hypixel
                // cancels the moment "Cancel Auction" is clicked and opens NO
                // confirm window, so the `window_title.contains("Confirm")` arm
                // of the CancellingAuction flow never runs and the cancel
                // watchdog logs "No follow-up window after 2s" instead — which
                // meant `AuctionCancelled` was never emitted and no webhook was
                // ever sent for a cancel, from the web panel or anywhere else.
                // Emitting here covers every route into a cancellation: panel,
                // backend command, /trex, or the user doing it by hand in game.
                if let Some(item) = parse_cancelled_auction_message(&clean_message) {
                    // The bid is only known when WE asked for this cancel; a
                    // hand-cancelled auction reports 0 rather than a wrong number.
                    let requested = state.cancel_auction_item_name.read().clone();
                    let bid = if !requested.is_empty() && relist_match_names(&requested, &item) {
                        (*state.cancel_auction_starting_bid.read()).max(0) as u64
                    } else {
                        0
                    };
                    let cancel_uuid = serde_json::to_string(&chat.message())
                        .ok()
                        .as_deref()
                        .and_then(extract_viewauction_uuid)
                        .or_else(|| extract_viewauction_uuid(&clean_message));
                    emit_auction_cancelled(&state, item, bid, cancel_uuid, "chat confirmation");
                }
            } else if clean_message.contains("[Auction]")
                && clean_message.contains("bought")
                && clean_message.contains("for")
                && clean_message.contains("coins")
            {
                // "[Auction] <buyer> bought <item> for <price> coins"
                // Always claim sold auctions. The active_auction_listings filter was
                // previously used for coop filtering but it is an in-memory set that
                // is lost on restart and does not track items listed manually or via
                // /cofl sell — causing sold auctions like the Hyperion to be silently
                // skipped. Attempting to claim a coop member's sale is harmless
                // (the AH UI simply won't show a claim button).
                if let Some((buyer, item_name, price)) = parse_sold_message(&clean_message) {
                    // Skip if the buyer is our own bot — Hypixel sends "[Auction] OurName
                    // bought X for Y coins" as a purchase notification to the buyer as well.
                    // Without this check the bot would treat its own purchase as a sale,
                    // producing a false "Item Sold (Loss)" webhook with 0s time-to-sell.
                    let own_name = state.ingame_name.read().clone();
                    if !own_name.is_empty() && buyer.eq_ignore_ascii_case(&own_name) {
                        debug!("[Auction] Ignoring own purchase notification: \"{}\" bought \"{}\" for {}", buyer, item_name, price);
                    } else {
                        let item_key =
                            crate::bot::handlers::BotEventHandlers::remove_color_codes(&item_name)
                                .to_lowercase();
                        // Housekeeping: remove from active listings if present
                        state.active_auction_listings.write().remove(&item_key);
                        // Try to extract the auction UUID from the JSON representation of the
                        // chat message first — Hypixel embeds "/viewauction <UUID>" in the
                        // clickEvent of the "CLICK" component, which is invisible in plain text
                        // but present in the serialised FormattedText JSON.  We try the JSON
                        // path first because for Hypixel sold messages the UUID is *only* in
                        // the click event, so trying plain text first would always fail.
                        let uuid = serde_json::to_string(&chat.message())
                            .ok()
                            .as_deref()
                            .and_then(extract_viewauction_uuid)
                            .or_else(|| extract_viewauction_uuid(&clean_message));
                        if let Some(ref u) = uuid {
                            info!("[AH] Extracted viewauction UUID for claim: {}", u);
                            let mut sold_queue = state.claim_sold_uuid_queue.write();
                            if !sold_queue.iter().any(|queued| queued == u) {
                                if sold_queue.len() >= MAX_CLAIM_SOLD_UUID_QUEUE {
                                    sold_queue.pop_front();
                                }
                                sold_queue.push_back(u.clone());
                            }
                        }
                        *state.claim_sold_uuid.write() = uuid.clone();
                        // An auction sold — a slot is now free; clear the auction-limit flag.
                        if state.auction_at_limit.load(Ordering::Relaxed) {
                            info!("[Auction] Auction sold, clearing auction-limit flag");
                            state.auction_at_limit.store(false, Ordering::Relaxed);
                        }
                        let _ = state.event_tx.send(BotEvent::ItemSold {
                            item_name,
                            price,
                            buyer,
                            auction_uuid: uuid,
                            purse: state.get_purse(),
                        });
                    }
                }
            } else if clean_message.contains("You already have an item in the auction slot") {
                // Hypixel rejected our item placement — there was already an item in the slot.
                // Close the window (returning the stuck item to inventory) and retry the flow,
                // up to MAX_AUCTION_STUCK_ITEM_RETRIES times to avoid packet-spam kicks.
                if *state.bot_state.read() == BotState::Selling {
                    // fetch_add returns the *previous* value, so attempt 0..2 are the
                    // 3 retry attempts (when MAX is 3); attempt 3 triggers the give-up.
                    let attempt = state
                        .auction_stuck_item_retries
                        .fetch_add(1, Ordering::Relaxed);

                    // Common to both paths: abort current flow.
                    state.auction_sell_aborted.store(true, Ordering::Relaxed);
                    let window_id = *state.last_window_id.read();
                    if window_id > 0 {
                        // Click slot 13 (auction preview slot) to explicitly remove
                        // the stuck item before closing.  Simply closing the window
                        // does NOT always clear Hypixel's internal auction-slot state,
                        // causing the same error on retry.  Clicking the slot tells the
                        // server to return the item to the player's inventory.
                        info!(
                            "[Auction] Clicking slot 13 to clear stuck item before closing window"
                        );
                        send_raw_click(&bot, window_id, 13);
                        send_raw_close(&bot, window_id, &state.handlers);
                    }

                    if attempt >= MAX_AUCTION_STUCK_ITEM_RETRIES {
                        warn!(
                            "[Auction] ABORTING: stuck item in auction slot after {} retries — giving up and blocking further listings",
                            attempt
                        );
                        state.auction_slot_blocked.store(true, Ordering::Relaxed);
                        *state.bot_state.write() = BotState::Idle;
                    } else {
                        warn!(
                            "[Auction] ABORTING: \"{}\" — closing window to remove stuck item and retrying (attempt {}/{})",
                            clean_message, attempt + 1, MAX_AUCTION_STUCK_ITEM_RETRIES
                        );
                        // Restart the auction flow: reset step and re-open /ah after a
                        // delay so Hypixel processes the window close first.
                        *state.auction_step.write() = AuctionStep::Initial;
                        let bot_clone = bot.clone();
                        let state_clone = state.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(tokio::time::Duration::from_millis(
                                AUCTION_RETRY_AFTER_STUCK_ITEM_MS,
                            ))
                            .await;
                            // Only retry if still in Selling state (not interrupted by another command)
                            if *state_clone.bot_state.read() == BotState::Selling {
                                info!("[Auction] Retrying auction after removing stuck item — sending /ah");
                                state_clone
                                    .auction_sell_aborted
                                    .store(false, Ordering::Relaxed);
                                send_chat_command(&bot_clone, "/ah");
                            }
                        });
                    }
                }
            } else if *state.bot_state.read() == BotState::Selling
                && is_auction_limit_chat_message(&clean_message)
            {
                // Hypixel refused a create because the profile's auction slots
                // are full (cap includes co-op bonus slots). Latch the flag so
                // queued listings stop, and close any open create window.
                warn!(
                    "[Auction] Auction limit reached (chat): \"{}\" — going idle",
                    clean_message
                );
                state.auction_at_limit.store(true, Ordering::Relaxed);
                if *state.bot_state.read() == BotState::Selling {
                    let window_id = *state.last_window_id.read();
                    if window_id > 0 {
                        send_raw_close(&bot, window_id, &state.handlers);
                    }
                    *state.bot_state.write() = BotState::Idle;
                }
            } else if clean_message.contains("BIN Auction started for") {
                // "BIN Auction started for <item>!" — Hypixel's confirmation that our listing
                // was accepted.  Emit AuctionListed using the context stored in state.
                // This matches TypeScript sellHandler.ts messageListener pattern.
                let item = state.auction_item_name.read().clone();
                let bid = *state.auction_starting_bid.read();
                let dur = *state.auction_duration_hours.read();
                let listed_uuid = serde_json::to_string(&chat.message())
                    .ok()
                    .as_deref()
                    .and_then(extract_viewauction_uuid)
                    .or_else(|| extract_viewauction_uuid(&clean_message));

                // Diagnostic safety check: verify the listed item roughly matches what
                // we intended.  Hypixel includes reforge/star prefixes (e.g. "Withered
                // Valkyrie ✪✪✪✪✪➌") that may not appear in our item_name, so we do a
                // best-effort bidirectional substring comparison.  This is purely a log
                // diagnostic — the auction is already created at this point.
                if let Some(actual_item) = clean_message
                    .split("BIN Auction started for ")
                    .nth(1)
                    .and_then(|s| s.strip_suffix('!'))
                {
                    let actual_clean =
                        crate::bot::handlers::BotEventHandlers::remove_color_codes(actual_item)
                            .trim()
                            .to_lowercase();
                    let intended_clean =
                        crate::bot::handlers::BotEventHandlers::remove_color_codes(&item)
                            .trim()
                            .to_lowercase();
                    if !intended_clean.is_empty()
                        && !actual_clean.contains(&intended_clean)
                        && !intended_clean.contains(&actual_clean)
                    {
                        error!(
                            "[Auction] ITEM MISMATCH! Intended: \"{}\" but Hypixel listed: \"{}\". \
                             This may indicate the wrong item was sold!",
                            item, actual_item
                        );
                    }
                }

                // Track this as our active listing for coop sale filtering
                if !item.is_empty() {
                    let item_key =
                        crate::bot::handlers::BotEventHandlers::remove_color_codes(&item)
                            .to_lowercase();
                    state.active_auction_listings.write().insert(item_key);
                    // Persisted ownership history: this is the record that lets
                    // `only_claim_own_auctions` tell our sold auctions apart from
                    // a co-op member's in the shared Manage Auctions window.
                    crate::auction_ownership::note_own_listing(&item, bid as i64);
                    // Remember when it went up: a listing still in its grace
                    // period shows no "Ends in:" line, so this is the only way
                    // to know its end time until the next Manage Auctions look.
                    let listed_name = clean_message
                        .split("BIN Auction started for ")
                        .nth(1)
                        .and_then(|s| s.strip_suffix('!'))
                        .unwrap_or(&item);
                    note_listing_time(
                        listed_name,
                        bid as i64,
                        dur,
                        chrono::Utc::now().timestamp_millis(),
                    );
                }
                // Listing succeeded — clear any stale auction-limit flag and
                // reset the stuck-item retry counter so the next SellToAuction
                // starts with a fresh count.
                state.auction_at_limit.store(false, Ordering::Relaxed);
                state.auction_stuck_item_retries.store(0, Ordering::Relaxed);
                if !item.is_empty() {
                    info!(
                        "[Auction] Chat confirmed listing of \"{}\" @ {} coins ({}h)",
                        item, bid, dur
                    );
                    let _ = state.event_tx.send(BotEvent::AuctionListed {
                        item_name: item,
                        starting_bid: bid,
                        duration_hours: dur,
                        auction_uuid: listed_uuid,
                        purse: state.get_purse(),
                    });
                }
            } else if clean_message.contains("This BIN sale is still in its grace period!") {
                // Every grace refusal below the pair's Buy number can be an
                // earlier Buy-only bed click; the Nth and later ones cannot. So
                // reaching N means bed skip's Buy arrived before the lift, and
                // its Confirm went to a window that never opened. This holds
                // however the bed loop ends, including the contested losses
                // where the settle check never gets to look.
                let replies = BED_SKIP_GRACE_REPLIES.fetch_add(1, Ordering::AcqRel) + 1;
                let pair_buy_nth = BED_SKIP_PAIR_BUY_NTH.load(Ordering::Acquire);
                if pair_buy_nth > 0 && replies >= pair_buy_nth {
                    BED_SKIP_PAIR_BUY_NTH.store(0, Ordering::Relaxed);
                    trip_bed_skip(
                        &state,
                        "Hypixel refused a Buy click sent after the pair as still in its grace period, so the pair reached it before the lift and its Confirm went to a window that never opened",
                    );
                }
                // Hypixel rejected the buy click because the BIN is in its grace period,
                // but slot 31 already shows gold_nugget (not a bed).  Keep clicking every
                // 100 ms until the Confirm Purchase window opens — matches
                // AutoBuy.initBedSpam() which clicks whenever slotName === "gold_nugget".
                //
                // Not while the bed-timing loop runs: its own bed clicks draw this
                // message, and it already clicks slot 31 the moment gold_nugget
                // shows. A second clicker on the same slot sends a second buy click.
                if *state.bot_state.read() == BotState::Purchasing
                    && !state.bed_timing_active.load(Ordering::Relaxed)
                {
                    let already_active =
                        state.grace_period_spam_active.swap(true, Ordering::Relaxed);
                    if !already_active {
                        let bot_clone = bot.clone();
                        let window_id = *state.last_window_id.read();
                        let shared_window_id = state.last_window_id.clone();
                        let bot_state = state.bot_state.clone();
                        let spam_flag = state.grace_period_spam_active.clone();
                        let click_interval_ms = state.bed_spam_click_delay.max(1);
                        info!(
                            "[AH] Grace period detected — starting bed spam ({} ms interval)",
                            click_interval_ms
                        );
                        tokio::spawn(async move {
                            const MAX_FAILED_CLICKS: usize = 5;
                            let mut failed_clicks: usize = 0;
                            loop {
                                tokio::time::sleep(tokio::time::Duration::from_millis(
                                    click_interval_ms,
                                ))
                                .await;
                                let current_window_id = *shared_window_id.read();
                                if current_window_id != window_id {
                                    info!(
                                        "[AH] Grace period spam: window changed ({} -> {}), stopping",
                                        window_id, current_window_id
                                    );
                                    break;
                                }
                                let current_kind = {
                                    let menu =
                                        bot_clone.menu().expect("client inventory unavailable");
                                    let slots = menu.slots();
                                    slots
                                        .get(31)
                                        .map(|s| {
                                            if s.is_empty() {
                                                "air".to_string()
                                            } else {
                                                s.kind().to_string().to_lowercase()
                                            }
                                        })
                                        .unwrap_or_else(|| "air".to_string())
                                };
                                if current_kind.contains("air") {
                                    info!("[AH] Grace period spam: window closed");
                                    *bot_state.write() = BotState::Idle;
                                    break;
                                } else if current_kind.contains("gold_nugget") {
                                    // Grace period may still be active — keep clicking.
                                    // Reset failed counter: slot is correct, just waiting.
                                    failed_clicks = 0;
                                    click_window_slot(&bot_clone, &shared_window_id, window_id, 31)
                                        .await;
                                } else {
                                    failed_clicks += 1;
                                    debug!(
                                        "[AH] Grace period spam: slot 31 = {} (failed {}/{})",
                                        current_kind, failed_clicks, MAX_FAILED_CLICKS
                                    );
                                    if failed_clicks >= MAX_FAILED_CLICKS {
                                        warn!(
                                            "[AH] Grace period spam stopped after {} failed clicks",
                                            failed_clicks
                                        );
                                        *bot_state.write() = BotState::Idle;
                                        break;
                                    }
                                }
                            }
                            spam_flag.store(false, Ordering::Relaxed);
                        });
                    }
                }
            }

            // Detect bazaar order limit ("You reached your maximum of XY Bazaar orders!")
            // and clear it when an order fills ("Claimed ... coins from ...").
            if clean_message.contains("You reached your maximum of")
                && clean_message.contains("Bazaar orders")
            {
                warn!("[Bazaar] Order limit reached — pausing bazaar flips until a slot frees up");
                state.bazaar_at_limit.store(true, Ordering::Relaxed);
            } else if clean_message.contains("[Bazaar]")
                && (clean_message.contains("coins from selling")
                    || clean_message.contains("coins from buying"))
            {
                // An order was collected — a slot is now free
                if state.bazaar_at_limit.load(Ordering::Relaxed) {
                    info!("[Bazaar] Order collected, clearing order-limit flag");
                    state.bazaar_at_limit.store(false, Ordering::Relaxed);
                }
            }

            // Detect bazaar daily sell value limit
            if clean_message.contains("You reached the daily limit")
                && clean_message.contains("bazaar")
            {
                warn!(
                    "[Bazaar] Daily sell value limit reached — pausing bazaar flips until 0:00 UTC"
                );
                state.bazaar_daily_limit.store(true, Ordering::Relaxed);
            }

            // Detect bazaar order rejection ("Your price isn't competitive enough")
            // so the confirm handler knows not to emit BazaarOrderPlaced.
            if clean_message.contains("[Bazaar]")
                && clean_message.contains("Your price isn't competitive enough")
            {
                warn!("[Bazaar] Order rejected — price not competitive");
                state.bazaar_order_rejected.store(true, Ordering::Relaxed);
            }

            // Detect "[Bazaar] Your Buy Order/Sell Offer for X was filled!" — trigger a
            // ManageOrders run so the filled items are collected promptly.
            if let Some((filled_item, is_buy)) = parse_bazaar_filled_notification(&clean_message) {
                info!(
                    "[BazaarOrders] Order fill notification — {} \"{}\"",
                    if is_buy { "BUY" } else { "SELL" },
                    filled_item
                );
                let _ = state.event_tx.send(BotEvent::BazaarOrderFilled {
                    item_name: filled_item,
                    is_buy_order: is_buy,
                });
            }

            // Detect "You don't have the space required to claim that!" and set the
            // inventory_full flag so ManageOrders can stop and log remaining orders.
            // Verify actual slot count to avoid a stale flag if inventory was freed
            // between the server sending the message and us processing it.
            if clean_message.contains("don't have the space required to claim") {
                let empty = count_empty_player_slots(&bot);
                if empty < MIN_FREE_SLOTS_FOR_BUY as usize {
                    warn!(
                        "[ManageOrders] Inventory full — {} empty slots, logging unclaimed orders",
                        empty
                    );
                    state.inventory_full.store(true, Ordering::Relaxed);
                } else {
                    info!("[ManageOrders] Claim-space warning but {} empty slots — ignoring stale message", empty);
                }
            }

            // Detect "You have X item(s) stashed away!" — Hypixel sends this both
            // when items are newly stashed AND as a periodic reminder while any
            // stashed items exist.  Only set inventory_full if the player
            // inventory actually has very few free slots (≤ 2), because the
            // reminder keeps firing long after the player frees space via
            // instasell or other means.
            if clean_message.contains("stashed away") {
                let empty = count_empty_player_slots(&bot);
                if empty < MIN_FREE_SLOTS_FOR_BUY as usize {
                    warn!(
                        "[ManageOrders] Items stashed and inventory nearly full ({} empty slots)",
                        empty
                    );
                    state.inventory_full.store(true, Ordering::Relaxed);
                } else {
                    debug!("[ManageOrders] Stashed-away reminder ignored — inventory has {} empty slots", empty);
                }
            }

            // Detect "Inventory full? Don't forget to check out your Storage
            // inside the SkyBlock Menu!" — Hypixel sends this frequently when
            // the player's inventory is full.  Only set the flag when inventory
            // truly has very few free slots, in case the message arrives after
            // the player freed space (e.g. via manual instasell).
            if clean_message.contains("Inventory full?") {
                let empty = count_empty_player_slots(&bot);
                if empty < MIN_FREE_SLOTS_FOR_BUY as usize {
                    warn!(
                        "[ManageOrders] Inventory full hint detected ({} empty slots)",
                        empty
                    );
                    state.inventory_full.store(true, Ordering::Relaxed);
                } else {
                    debug!(
                        "[ManageOrders] Inventory-full hint ignored — inventory has {} empty slots",
                        empty
                    );
                }
            }

            // Detect "You don't have anything to sell!" during SellingInventoryBz
            // — Hypixel sends this when inventory has no instasellable items.
            if clean_message.contains("don't have anything to sell")
                && *state.bot_state.read() == BotState::SellingInventoryBz
            {
                info!("[SellInventoryBz] Nothing to sell — closing window and going idle");
                *state.bazaar_step.write() = BazaarStep::Initial;
                let wid = *state.last_window_id.read();
                if wid > 0 {
                    send_raw_close(&bot, wid, &state.handlers);
                }
                *state.bot_state.write() = BotState::Idle;
            }

            // Check if we've teleported to island yet
            let teleported = *state.teleported_to_island.read();
            let join_time = *state.skyblock_join_time.read();

            // Look for messages indicating we're in SkyBlock and should go to island
            if let Some(join_time) = join_time {
                if !teleported {
                    // Check for timeout (if we've been waiting too long, try anyway)
                    let should_timeout = join_time.elapsed()
                        > tokio::time::Duration::from_secs(SKYBLOCK_JOIN_TIMEOUT_SECS);

                    // Check if message is a SkyBlock join confirmation
                    let skyblock_detected = is_skyblock_join_message(&clean_message);

                    if skyblock_detected || should_timeout {
                        // Mark as joined now that we've confirmed. The claim is
                        // atomic so the join-timeout timer and the watchdog can
                        // never run a second startup workflow alongside this.
                        if !claim_startup_transition(&state) {
                            // Another path already claimed it.
                        } else if should_timeout {
                            info!("Timeout waiting for SkyBlock confirmation - attempting to teleport to island anyway...");
                            spawn_startup_after_teleport(bot.clone(), &state);
                        } else {
                            info!("Detected SkyBlock join - teleporting to island...");
                            spawn_startup_after_teleport(bot.clone(), &state);
                        }
                    }
                }
            }
        }

        Event::Packet(packet) => {
            // Handle specific packets for window open/close and inventory updates
            match packet.as_ref() {
                ClientboundGamePacket::OpenScreen(open_screen) => {
                    // Record the instant the OpenScreen packet reaches our
                    // event handler via the Event::Packet channel pipeline.
                    let event_handler_at = std::time::Instant::now();

                    // If a purchase is in-flight, compare the ECS observer timestamp
                    // (set by PacketAcceleratorPlugin during apply_deferred) with the
                    // Event::Packet handler timestamp to measure pipeline overhead.
                    if let Some(t0) = *state.purchase_start_time.read() {
                        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        // Read the observer timestamp, dropping the lock immediately.
                        let observer_ts = state
                            .window_open_info
                            .read()
                            .as_ref()
                            .map(|info| info.timestamp);
                        if let Some(obs_ts) = observer_ts {
                            let observer_ms = obs_ts.duration_since(t0).as_secs_f64() * 1000.0;
                            let pipeline_ms =
                                event_handler_at.duration_since(obs_ts).as_secs_f64() * 1000.0;
                            info!(
                                "[Timing] /viewauction → window: ECS observer {:.1}ms, \
                                 Event::Packet handler {:.1}ms (+{:.1}ms pipeline overhead)",
                                observer_ms, total_ms, pipeline_ms
                            );
                        } else {
                            info!(
                                "[Timing] /viewauction → OpenScreen handler: {:.1}ms \
                                 (ECS observer did not fire — check PacketAcceleratorPlugin)",
                                total_ms
                            );
                        }
                    }

                    let window_id = open_screen.container_id;
                    let window_type = format!("{:?}", open_screen.menu_type);
                    let title = open_screen.title.to_string();

                    // Parse the title from JSON format
                    let parsed_title = state.handlers.parse_window_title(&title);

                    // Store window ID
                    *state.last_window_id.write() = window_id as u8;

                    state
                        .handlers
                        .handle_window_open(window_id as u8, &window_type, &parsed_title)
                        .await;

                    // Log the synchronous overhead of the OpenScreen handler
                    // itself (title parsing + state writes + logging).  This
                    // should be <1 ms; if it is significantly higher, a lock
                    // contention problem exists.
                    if let Some(t0) = *state.purchase_start_time.read() {
                        let handler_ms = event_handler_at.elapsed().as_secs_f64() * 1000.0;
                        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        info!(
                            "[Timing] OpenScreen handler overhead: {:.2}ms \
                             (total since /viewauction: {:.1}ms)",
                            handler_ms, total_ms
                        );
                    }
                    // Defer the (expensive) window-JSON rebuild so the event
                    // handler returns faster.  On the purchase path this is
                    // critical: ContainerSetContent may arrive in the very next
                    // packet frame and its handler must fire
                    // slot_data_notify.notify_waiters() without waiting for the
                    // JSON rebuild to finish.
                    {
                        let cache_bot = bot.clone();
                        let cache_state = state.clone();
                        tokio::spawn(async move {
                            rebuild_cached_window_json(&cache_bot, &cache_state);
                        });
                    }
                    if state
                        .event_tx
                        .send(BotEvent::WindowOpen(
                            window_id as u8,
                            window_type.clone(),
                            parsed_title.clone(),
                        ))
                        .is_err()
                    {
                        debug!("Failed to send WindowOpen event - receiver dropped");
                    }

                    // Spawn a 5-second watchdog: if this window is still open in an
                    // interactive bot state after 5 s it is considered stuck and is
                    // closed automatically.  Matches user requirement "guis should
                    // autoclose if not used for over 5 seconds".
                    // Exception: bed (grace-period) timing — the BIN Auction View must
                    // stay open for up to 60 s while waiting for the grace period to end.
                    // Also skips if a newer command started since this window was opened
                    // (prevents a stale watchdog from interrupting a new command).
                    {
                        let wdog_bot = bot.clone();
                        let wdog_wid = window_id as u8;
                        let wdog_state = state.bot_state.clone();
                        let wdog_last = state.last_window_id.clone();
                        let wdog_spam = state.grace_period_spam_active.clone();
                        let wdog_bed = state.bed_timing_active.clone();
                        let wdog_gen = state.command_generation.clone();
                        let wdog_gen_at_open = state.command_generation.load(Ordering::SeqCst);
                        let wdog_deadline = state.manage_orders_deadline.clone();
                        let wdog_bz_limit = state.bazaar_at_limit.clone();
                        let wdog_handlers = state.handlers.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                            // ManagingOrders owns its window for a full multi-click
                            // cancel/collect flow bounded by its OWN ~10s deadline
                            // (check_manage_orders_deadline) plus per-action
                            // confirmation waits. Firing the flat 5s close here yanks
                            // the window out from under that handler mid-click, which
                            // Hypixel reads as a desync ("Out of sync, check your
                            // internet connection!") and answers by dropping the bot
                            // into Limbo. So for ManagingOrders, wait out the handler's
                            // own deadline (+2s margin) before acting as the last-resort
                            // stuck-window net; the state is fully re-read afterwards, so
                            // if the handler already finished we do nothing.
                            if *wdog_state.read() == BotState::ManagingOrders {
                                // Copy the deadline out and drop the lock guard BEFORE
                                // awaiting — a parking_lot guard held across .await is
                                // not Send and would make this task unspawnable.
                                let deadline = *wdog_deadline.read();
                                if let Some(deadline) = deadline {
                                    let now = tokio::time::Instant::now();
                                    if now < deadline {
                                        tokio::time::sleep(
                                            (deadline - now) + tokio::time::Duration::from_secs(2),
                                        )
                                        .await;
                                    }
                                }
                            }
                            let still_open = *wdog_last.read() == wdog_wid;
                            let cur_state = *wdog_state.read();
                            let is_bed = wdog_bed.load(Ordering::Relaxed);
                            let is_interactive = matches!(
                                cur_state,
                                BotState::Purchasing
                                    | BotState::Bazaar
                                    | BotState::Selling
                                    | BotState::ClaimingPurchased
                                    | BotState::ClaimingSold
                                    | BotState::InstaSelling
                                    | BotState::CancellingAuction
                                    | BotState::SellingInventoryBz
                                    | BotState::ManagingOrders
                            );
                            // Only fire if no new command started since this window was opened.
                            let gen_unchanged = wdog_gen.load(Ordering::SeqCst) == wdog_gen_at_open;
                            if still_open && is_interactive && !is_bed && gen_unchanged {
                                warn!(
                                    "[GUI] Window {} open for >5 s in state {:?} — auto-closing",
                                    wdog_wid, cur_state
                                );
                                send_raw_close(&wdog_bot, wdog_wid, &wdog_handlers);
                                // Clean up ManagingOrders-specific state so the bot
                                // doesn't remain stuck with a stale deadline or the
                                // bazaar order-limit flag blocking new flips.
                                if cur_state == BotState::ManagingOrders {
                                    *wdog_deadline.write() = None;
                                    wdog_bz_limit.store(false, Ordering::Relaxed);
                                }
                                *wdog_state.write() = BotState::Idle;
                                wdog_spam.store(false, Ordering::Relaxed);
                            }
                        });
                    }

                    // Handle window interactions in a spawned task so this event
                    // handler returns immediately.  This is critical for the
                    // purchase flow: if ContainerSetContent arrives in a
                    // separate packet frame, its handler must be able to fire
                    // slot_data_notify.notify_waiters() without waiting for the
                    // OpenScreen handler to finish.
                    {
                        let bot_s = bot.clone();
                        let state_s = state.clone();
                        let title_s = parsed_title.clone();
                        tokio::spawn(async move {
                            let result = std::panic::AssertUnwindSafe(handle_window_interaction(
                                &bot_s,
                                &state_s,
                                window_id as u8,
                                &title_s,
                            ));
                            if let Err(e) = futures::FutureExt::catch_unwind(result).await {
                                error!(
                                    "[WindowHandler] panic in handle_window_interaction: {:?}",
                                    e
                                );
                            }
                        });
                    }
                }

                ClientboundGamePacket::PongResponse(pong) => {
                    // Reply to our F3+3 ping — measures true live-connection RTT.
                    crate::hypixel_ping::record_pong(pong.time);
                }

                ClientboundGamePacket::ContainerClose(_) => {
                    // Clear grace-period spam and bed-timing flags so a new BIN Auction View
                    // can start fresh.
                    state
                        .grace_period_spam_active
                        .store(false, Ordering::Relaxed);
                    *state.pending_purchase_at_ms.write() = None;
                    state.bed_timing_active.store(false, Ordering::Relaxed);
                    state.handlers.handle_window_close().await;
                    // Defer the window-JSON rebuild so the event handler returns
                    // quickly.  bot.menu() briefly locks the ECS World mutex; doing
                    // the full NBT-extraction + JSON-serialisation synchronously
                    // keeps that contention window open and delays the next ECS
                    // schedule cycle, contributing to slow frames.
                    {
                        let bot_close = bot.clone();
                        let state_close = state.clone();
                        tokio::spawn(async move {
                            rebuild_cached_window_json(&bot_close, &state_close);
                        });
                    }
                    if state.event_tx.send(BotEvent::WindowClose).is_err() {
                        debug!("Failed to send WindowClose event - receiver dropped");
                    }
                }

                ClientboundGamePacket::ContainerSetSlot(_slot_update) => {
                    // Wake the purchase handler FIRST so it can react to slot 31
                    // data on another thread without waiting for the inventory
                    // JSON rebuild.
                    state.slot_data_notify.notify_waiters();
                    // Debounce the inventory-JSON rebuild: individual slot updates
                    // can fire dozens of times per GUI interaction.  Each call locks
                    // the ECS World mutex (via bot.menu()) and serialises all
                    // inventory slots to JSON.  Coalescing into a single rebuild
                    // after the debounce window dramatically reduces both CPU usage
                    // and World-lock contention that causes slow ECS frames.
                    if !state
                        .inventory_cache_rebuild_scheduled
                        .swap(true, Ordering::Relaxed)
                    {
                        let bot_inv = bot.clone();
                        let state_inv = state.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(tokio::time::Duration::from_millis(
                                INVENTORY_CACHE_REBUILD_DEBOUNCE_MS,
                            ))
                            .await;
                            rebuild_cached_inventory_json(&bot_inv, &state_inv);
                            state_inv
                                .inventory_cache_rebuild_scheduled
                                .store(false, Ordering::Relaxed);
                        });
                    }
                    // Debounce the window-JSON rebuild: individual slot updates can fire
                    // dozens of times per GUI interaction.  Coalesce them into a single
                    // rebuild after the debounce window to avoid excessive CPU from
                    // repeated NBT extraction + JSON serialisation.
                    if !state
                        .window_cache_rebuild_scheduled
                        .swap(true, Ordering::Relaxed)
                    {
                        let bot_clone = bot.clone();
                        let state_clone = state.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(tokio::time::Duration::from_millis(
                                WINDOW_CACHE_REBUILD_DEBOUNCE_MS,
                            ))
                            .await;
                            rebuild_cached_window_json(&bot_clone, &state_clone);
                            state_clone
                                .window_cache_rebuild_scheduled
                                .store(false, Ordering::Relaxed);
                        });
                    }
                }

                ClientboundGamePacket::ContainerSetContent(_content) => {
                    // Log when ContainerSetContent arrives during a purchase
                    // flow — this populates slot 31 and unblocks the buy-click.
                    if let Some(t0) = *state.purchase_start_time.read() {
                        if *state.bot_state.read() == BotState::Purchasing {
                            info!(
                                "[Timing] /viewauction → ContainerSetContent: {:.1}ms",
                                t0.elapsed().as_secs_f64() * 1000.0
                            );
                        }
                    }
                    // Wake the purchase handler FIRST so it can react to slot 31
                    // data on another thread without waiting for the inventory
                    // JSON rebuild.
                    state.slot_data_notify.notify_waiters();
                    // Defer both JSON rebuilds so the event handler returns quickly.
                    // Each rebuild calls bot.menu() which briefly locks the ECS World
                    // mutex; running them synchronously keeps the handler blocked for
                    // 20-50 ms of NBT extraction + JSON serialisation, starving
                    // subsequent event processing and increasing World-lock contention
                    // with the ECS schedule loop (causing slow frames).
                    {
                        let bot_inv = bot.clone();
                        let state_inv = state.clone();
                        tokio::spawn(async move {
                            rebuild_cached_inventory_json(&bot_inv, &state_inv);
                        });
                    }
                    {
                        let bot_win = bot.clone();
                        let state_win = state.clone();
                        tokio::spawn(async move {
                            rebuild_cached_window_json(&bot_win, &state_win);
                        });
                    }
                }

                // Sign prompts are client-side signs: BlockUpdate places the sign,
                // BlockEntityData fills its text, OpenSignEditor opens it. Track
                // the text so the reply echoes the pre-filled lines like vanilla.
                ClientboundGamePacket::BlockUpdate(pkt) => {
                    sign_text::on_block_update(pkt.pos);
                }
                ClientboundGamePacket::BlockEntityData(pkt) => {
                    sign_text::on_block_entity_data(pkt.pos, &pkt.tag);
                }

                ClientboundGamePacket::OpenSignEditor(pkt) => {
                    // Hypixel sends this when the bot clicks "Custom Amount", "Custom Price"
                    // (bazaar), slot 31 (auction price), or slot 16 in "Auction Duration".
                    // We respond immediately with ServerboundSignUpdate to write the value
                    // (matching TypeScript's bot._client.once('open_sign_entity')).
                    let bot_state = *state.bot_state.read();
                    if bot_state == BotState::Bazaar {
                        let step = *state.bazaar_step.read();
                        let pos = pkt.pos;
                        let slot = pkt.slot;

                        let text_to_write = match step {
                            BazaarStep::SetAmount => {
                                let amount = *state.bazaar_amount.read();
                                info!("[Bazaar] Sign opened for amount — writing: {}", amount);
                                amount.to_string()
                            }
                            BazaarStep::SetPrice => {
                                let price = *state.bazaar_price_per_unit.read();
                                let s = format_price_for_sign(price);
                                info!("[Bazaar] Sign opened for price — writing: {}", s);
                                s
                            }
                            BazaarStep::SelectOrderType => {
                                // Hypixel opened a sign directly after clicking "Create Sell/Buy Order"
                                // (direct-sign flow — no intermediate "Custom Price" GUI button).
                                // Treat this as the price sign (matching TypeScript behaviour where
                                // sell offers go straight to the price sign).
                                let price = *state.bazaar_price_per_unit.read();
                                let s = format_price_for_sign(price);
                                info!("[Bazaar] Sign opened at SelectOrderType (direct sign) — writing price: {}", s);
                                *state.bazaar_step.write() = BazaarStep::SetPrice;
                                s
                            }
                            _ => {
                                warn!("[Bazaar] Unexpected sign opened at step {:?}", step);
                                return Ok(());
                            }
                        };

                        // Line 1 is the typed value, lines 2-4 echo what Hypixel
                        // pre-filled, exactly what vanilla's SignEditScreen sends.
                        let lines = sign_text::update_lines(pos, slot, text_to_write);
                        info!("[Bazaar] Sign lines sent: {:?}", lines);
                        let packet = ServerboundSignUpdate { pos, slot, lines };
                        bot.write_packet(packet);
                    } else if bot_state == BotState::Selling {
                        // Auction sign handler — matches TypeScript's setAuctionDuration and
                        // bot._client.once('open_sign_entity') for price in sellHandler.ts
                        if state.auction_sell_aborted.load(Ordering::Relaxed) {
                            warn!("[Auction] Sign opened but auction sell aborted — skipping");
                            return Ok(());
                        }
                        let step = *state.auction_step.read();
                        let pos = pkt.pos;
                        let slot = pkt.slot;

                        let (text_to_write, next_step) = match step {
                            AuctionStep::PriceSign => {
                                let price = *state.auction_starting_bid.read();
                                info!("[Auction] Sign opened for price — writing: {}", price);
                                (price.to_string(), AuctionStep::SetDuration)
                            }
                            AuctionStep::DurationSign => {
                                let hours = *state.auction_duration_hours.read();
                                info!(
                                    "[Auction] Sign opened for duration — writing: {} hours",
                                    hours
                                );
                                (hours.to_string(), AuctionStep::ConfirmSell)
                            }
                            _ => {
                                warn!("[Auction] Unexpected sign opened at step {:?}", step);
                                return Ok(());
                            }
                        };

                        *state.auction_step.write() = next_step;
                        // Line 1 is the typed value, lines 2-4 echo what Hypixel
                        // pre-filled, exactly what vanilla's SignEditScreen sends.
                        let lines = sign_text::update_lines(pos, slot, text_to_write);
                        info!("[Auction] Sign lines sent: {:?}", lines);
                        let packet = ServerboundSignUpdate { pos, slot, lines };
                        bot.write_packet(packet);
                    }
                }

                // Hypixel is moving the player to another server. Vanilla
                // builds a fresh ClientPacketListener, and with it an empty
                // Scoreboard, when configuration finishes, so the old
                // server's sidebar never survives the move. Clear ours too:
                // the island guard must not read the lobby board as current.
                ClientboundGamePacket::StartConfiguration(_) => {
                    state.scoreboard_scores.write().clear();
                    *state.sidebar_objective.write() = None;
                    state.scoreboard_teams.write().clear();
                    info!("[Scoreboard] Configuration started (server transfer): sidebar cleared");
                }

                // ---- Scoreboard packets ----
                // Track scoreboard data from Hypixel SkyBlock sidebar.
                // The sidebar contains player purse, stats, etc. which COFL uses
                // to validate flip eligibility (e.g. purse check before buying).
                ClientboundGamePacket::SetDisplayObjective(pkt) => {
                    // Slot 1 = sidebar
                    if matches!(pkt.slot, DisplaySlot::Sidebar) {
                        *state.sidebar_objective.write() = Some(pkt.objective_name.clone());
                        debug!(
                            "[Scoreboard] Sidebar objective set to: {}",
                            pkt.objective_name
                        );
                    }
                }

                ClientboundGamePacket::SetScore(pkt) => {
                    // Store score entry: objective -> owner -> (display, score)
                    // Hypixel SkyBlock encodes sidebar text in the owner field;
                    // the optional display override is absent for most entries.
                    let display_text = pkt
                        .display
                        .as_ref()
                        .and_then(|d| {
                            let s = d.to_string();
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        })
                        .unwrap_or_else(|| pkt.owner.clone());
                    state
                        .scoreboard_scores
                        .write()
                        .entry(pkt.objective_name.clone())
                        .or_default()
                        .insert(pkt.owner.clone(), (display_text, pkt.score));
                }

                ClientboundGamePacket::ResetScore(pkt) => {
                    // Remove a score entry
                    let mut scores = state.scoreboard_scores.write();
                    if let Some(obj_name) = &pkt.objective_name {
                        if let Some(objective) = scores.get_mut(obj_name.as_str()) {
                            objective.remove(&pkt.owner);
                        }
                    } else {
                        // Remove from all objectives
                        for objective in scores.values_mut() {
                            objective.remove(&pkt.owner);
                        }
                    }
                }

                ClientboundGamePacket::SetPlayerTeam(pkt) => {
                    // Track team prefix/suffix for scoreboard display.
                    // Hypixel SkyBlock uses team-based encoding: the team prefix
                    // contains the actual visible text; the score entry owner (e.g. §y)
                    // is used only as a unique identifier.
                    let mut teams = state.scoreboard_teams.write();
                    match &pkt.method {
                        TeamMethod::Add((params, members)) => {
                            let prefix = params.player_prefix.to_string();
                            let suffix = params.player_suffix.to_string();
                            teams.insert(pkt.name.clone(), (prefix, suffix, members.clone()));
                        }
                        TeamMethod::Remove => {
                            teams.remove(&pkt.name);
                        }
                        TeamMethod::Change(params) => {
                            let prefix = params.player_prefix.to_string();
                            let suffix = params.player_suffix.to_string();
                            let (entry_prefix, entry_suffix, _) = teams
                                .entry(pkt.name.clone())
                                .or_insert_with(|| (String::new(), String::new(), Vec::new()));
                            *entry_prefix = prefix;
                            *entry_suffix = suffix;
                        }
                        TeamMethod::Join(members) => {
                            let (_, _, entry_members) = teams
                                .entry(pkt.name.clone())
                                .or_insert_with(|| (String::new(), String::new(), Vec::new()));
                            entry_members.extend(members.clone());
                        }
                        TeamMethod::Leave(members) => {
                            if let Some((_, _, entry_members)) = teams.get_mut(&pkt.name) {
                                let leaving: std::collections::HashSet<&String> =
                                    members.iter().collect();
                                entry_members.retain(|m| !leaving.contains(m));
                            }
                        }
                    }
                }

                _ => {}
            }
        }

        Event::Disconnect(reason) => {
            info!("Bot disconnected: {:?}", reason);
            let reason_str = format!("{:?}", reason);
            if state
                .event_tx
                .send(BotEvent::Disconnected(reason_str))
                .is_err()
            {
                debug!("Failed to send Disconnected event - receiver dropped");
            }
        }

        _ => {}
    }

    Ok(())
}

/// If `disconnect_requested` is set, clears it, calls `bot.disconnect()`, and returns `true`.
/// The caller should return immediately when this returns `true`.
/// Force the client offline and keep it offline.
///
/// azalea 0.16 removed the built-in auto-reconnect plugin — a single client no
/// longer rejoins on its own — so `bot.disconnect()` is sufficient to stay
/// offline. We still call this from `event_handler` on every event while
/// `disconnect_requested` is set, so that if anything (e.g. a swarm-level
/// reconnect) re-establishes the connection during a break, the resulting
/// `Login` event drops it again. The post-break process restart clears the flag.
fn enforce_offline(bot: &Client) {
    bot.disconnect();
}

fn handle_disconnect_if_requested(bot: &Client, state: &BotClientState) -> bool {
    if state.disconnect_requested.load(Ordering::Acquire) {
        info!("[CommandProcessor] Disconnect requested — going offline (auto-reconnect disabled)");
        // NOTE: deliberately do NOT clear `disconnect_requested`. event_handler
        // keeps enforcing offline on every event so any auto-reconnect is
        // immediately dropped again. The flag is reset only by the post-break
        // process restart.
        enforce_offline(bot);
        true
    } else {
        false
    }
}

/// Process queued bot commands independently from the Azalea event stream.
///
/// Previously commands were only drained opportunistically from `event_handler`,
/// which meant a `PurchaseAuction` could sit idle until the next packet/event.
/// This dedicated loop removes that extra scheduling jitter.
async fn command_processor(bot: Client, state: BotClientState) {
    loop {
        // Check for a pending disconnect request before waiting for the next command.
        if handle_disconnect_if_requested(&bot, &state) {
            return;
        }

        let command = {
            let mut command_rx = state.command_rx.lock().await;
            // Use a short timeout so we can re-check disconnect_requested periodically.
            tokio::time::timeout(tokio::time::Duration::from_millis(200), command_rx.recv()).await
        };

        match command {
            // Timeout — loop back and re-check disconnect_requested.
            Err(_elapsed) => continue,
            Ok(None) => {
                debug!("Bot command channel closed; stopping command processor");
                break;
            }
            Ok(Some(cmd)) => {
                // Re-check disconnect flag; don't execute more commands if we're about to disconnect.
                if handle_disconnect_if_requested(&bot, &state) {
                    return;
                }
                execute_command(&bot, &cmd, &state).await;
            }
        }
    }
}

/// Execute a command from the command queue
async fn execute_command(bot: &Client, command: &QueuedCommand, state: &BotClientState) {
    use crate::types::CommandType;

    // Increment the command generation counter so the GUI watchdog knows a new
    // command has started and should not auto-close windows from a previous command.
    state.command_generation.fetch_add(1, Ordering::SeqCst);
    // A purchase arms the in-frame buy click below; any newer command ends it.
    state.instant_buy.store(INSTANT_BUY_OFF, Ordering::Release);

    info!("Executing command: {:?}", command.command_type);

    // Safety net: close any stale GUI window that is still open before executing
    // a new command.  Sending chat commands (e.g. /pickupstash, /ah, /bz) while a
    // window is open causes Hypixel to respond "You cannot pick these items up while
    // in an inventory" or silently fail.  Closing the window first prevents the bot
    // from being stuck "in an inventory".
    if let Some(open_wid) = state.handlers.current_window_id() {
        warn!(
            "[SafeClose] Closing window {} before executing {}",
            open_wid,
            command.command_type.display_name()
        );
        send_raw_close(bot, open_wid, &state.handlers);
        tokio::time::sleep(tokio::time::Duration::from_millis(WINDOW_CLOSE_DELAY_MS)).await;
    }

    match &command.command_type {
        CommandType::SendChat { message } => {
            // Send chat message to Minecraft
            info!("Sending chat message: {}", message);
            if message.starts_with('/') {
                if is_viewauction_command(message) {
                    // Arm the Idle auto-buy for the view this opens, and remember
                    // which auction id is being viewed for purchase attribution.
                    *state.manual_viewauction_at.write() = Some(std::time::Instant::now());
                    if let Some(uuid) = extract_viewauction_uuid(message) {
                        push_pending_purchase(state, uuid, None);
                    }
                }
                send_chat_command(bot, message);
            } else {
                bot.write_chat_packet(message);
            }
        }
        CommandType::PurchaseAuction { flip } => {
            // Send /viewauction command
            let uuid = match flip.uuid.as_deref().filter(|s| !s.is_empty()) {
                Some(u) => u,
                None => {
                    warn!(
                        "Cannot purchase auction for '{}': missing UUID",
                        flip.item_name
                    );
                    return;
                }
            };
            let chat_command = format!("/viewauction {}", uuid);
            push_pending_purchase(state, uuid.to_string(), Some(flip.item_name.clone()));

            info!("Sending chat command: {}", chat_command);

            // Clear stale observer data from any previous window so the timing
            // comparison in the OpenScreen handler is accurate for THIS purchase.
            *state.window_open_info.write() = None;
            // Reset the bed/nugget classifier for THIS purchase.
            *state.last_buy_via_bed.write() = None;
            *state.last_buy_escrow_at_ms.write() = None;
            *state.last_buy_speed_ms.write() = None;

            // Send /viewauction immediately — do NOT wait for tick alignment.
            // The server processes incoming packets at the end of each 50ms
            // tick anyway, so sending instantly means the packet lands in the
            // very next tick window.  Waiting for a tick boundary only added
            // up to 50ms of unnecessary latency.

            // Record buy-speed start time right before sending /viewauction
            // so the measurement covers command-send → coins-in-escrow (the
            // relevant metric), NOT flip-receive → escrow which includes
            // unrelated queue wait time.
            // Safe: commands execute sequentially from the queue processor.
            *state.purchase_start_time.write() = Some(std::time::Instant::now());
            // Clear the BIN-view-open marker; it's set when the auction view
            // actually opens, and buy speed is measured from there.
            *state.bin_view_open_time.write() = None;

            send_raw_chat_command(bot, &chat_command);

            // Store raw COFL purchaseAt timestamp.  It is only converted to a
            // local Instant later — and only when the auction turns out to be a
            // bed (grace-period) and bedtiming mode is enabled.
            *state.pending_purchase_at_ms.write() = flip.purchase_at_ms;

            // Reset fast-buy flag before setting state to Purchasing.
            state.fast_buy_clicked.store(false, Ordering::Relaxed);
            state.escrow_seen.store(false, Ordering::Relaxed);
            // No pre-click is out for this purchase yet. A `true` left by an
            // earlier one whose Confirm window never opened (an early bed skip
            // pair, a lost race) would make the Confirm Purchase handler hold
            // back its click for this purchase.
            state.skip_click_sent.store(false, Ordering::Relaxed);
            reset_bed_skip_before_purchase();

            // Set state to purchasing
            *state.bot_state.write() = BotState::Purchasing;
            // The view is at least one round trip away, so arming after the send
            // cannot miss it.
            state
                .instant_buy
                .store(INSTANT_BUY_AWAIT_VIEW, Ordering::Release);

            // ---- Fast-path purchase task ----
            // Fallback for the in-frame click (`instant_buy_on_packet`), which
            // normally claims `fast_buy_clicked` first, in the frame that
            // delivers slot 31. This task then finds the claim and stops.
            // Spawn a task that waits on the ECS observer's window_open_notify
            // (fires during apply_deferred, 20-70ms BEFORE Event::Packet delivers
            // the OpenScreen event).  When the BIN Auction View opens, this task
            // reads slot 31 and sends buy-click + skip-click immediately, bypassing
            // the Event::Packet pipeline overhead entirely.
            //
            // Anti-cheat safety:
            // - Still waits for the server to send OpenScreen before clicking
            // - Still checks slot 31 contains gold_nugget before any click
            // - Uses identical ServerboundContainerClick packets
            // - TCP ordering guarantees the server has prepared the window
            // - This is equivalent to having lower client-side latency
            {
                let fast_bot = bot.clone();
                let fast_state = state.clone();
                tokio::spawn(async move {
                    // Wait for the ECS observer to detect OpenScreen.
                    // The observer fires during apply_deferred (~20-70ms before
                    // Event::Packet would deliver it).  The /viewauction RTT is
                    // at least 50ms (one server tick) + network RTT, so this task
                    // is always waiting before the notification fires.
                    fast_state.window_open_notify.notified().await;

                    // Verify we're still purchasing (could have been aborted).
                    if *fast_state.bot_state.read() != BotState::Purchasing {
                        return;
                    }

                    // Read window info set by the ECS observer.
                    let info = fast_state.window_open_info.read().clone();
                    let info = match info {
                        Some(i) => i,
                        None => return,
                    };

                    let window_id = info.window_id as u8;
                    let title = fast_state.handlers.parse_window_title(&info.title);

                    if !title.contains("BIN Auction View") && !title.contains("Auction View") {
                        return;
                    }

                    // Mark when the BIN Auction View opened — buy speed is measured
                    // from here. Only set once per purchase (the fast path is the
                    // earliest detector).
                    {
                        let mut w = fast_state.bin_view_open_time.write();
                        if w.is_none() {
                            *w = Some(std::time::Instant::now());
                        }
                    }

                    if let Some(t0) = *fast_state.purchase_start_time.read() {
                        info!(
                            "[Timing] /viewauction → fast-path started: {:.1}ms",
                            t0.elapsed().as_secs_f64() * 1000.0
                        );
                    }

                    // Wait for slot 31 data — same safety gate as the Event::Packet
                    // path.  If OpenScreen and ContainerSetContent arrive in the same
                    // TCP segment (common), the ECS frame processes both before
                    // releasing the World lock, so slot 31 is already populated when
                    // we read it.
                    let slot_31_kind = {
                        let poll_deadline =
                            tokio::time::Instant::now() + tokio::time::Duration::from_millis(500);
                        let mut kind;
                        loop {
                            let notified = fast_state.slot_data_notify.notified();
                            let menu = fast_bot.menu().expect("client inventory unavailable");
                            let slots = menu.slots();
                            kind = slots
                                .get(31)
                                .map(|s| {
                                    if s.is_empty() {
                                        "air".to_string()
                                    } else {
                                        s.kind().to_string().to_lowercase()
                                    }
                                })
                                .unwrap_or_else(|| "air".to_string());
                            if kind != "air" || tokio::time::Instant::now() >= poll_deadline {
                                break;
                            }
                            let remaining = poll_deadline - tokio::time::Instant::now();
                            tokio::select! {
                                _ = notified => {}
                                _ = tokio::time::sleep(remaining) => {}
                            }
                        }
                        kind
                    };

                    if !slot_31_kind.contains("gold_nugget") {
                        // Not a buyable auction (bed, potato, feather, etc.).
                        // Only gold_nugget is the real, server-sent buy button, so
                        // we send NEITHER the buy click NOR the skip pre-click unless
                        // it is confirmed present. Let the Event::Packet handler deal
                        // with non-buyable cases.
                        return;
                    }

                    // Claim the buy click BEFORE sending it. The Event::Packet
                    // fallback runs concurrently and checks this same flag; the old
                    // code only set it after both clicks went out, so the fallback
                    // often fired too and the buy click and the skip pre-click were
                    // each sent twice (110 of 195 confirm windows on one account).
                    if fast_state.fast_buy_clicked.swap(true, Ordering::AcqRel) {
                        debug!("[AH] Fast-path: fallback already sent the buy click");
                        return;
                    }

                    // gold_nugget confirmed — slot 31 is the real, server-sent
                    // buy button, so clicking it now is clicking something that
                    // is actually there.  Click immediately (event-driven: we
                    // react the moment the confirmed state arrives, so the action
                    // resolves within one tick).
                    if let Some(t0) = *fast_state.purchase_start_time.read() {
                        info!(
                            "[Timing] /viewauction → fast-path buy click: {:.1}ms",
                            t0.elapsed().as_secs_f64() * 1000.0
                        );
                    }

                    // Buy click on the confirmed window/slot 31.
                    send_raw_click(&fast_bot, window_id, 31);

                    if fast_state.skip {
                        // Same-burst pre-click. The gold_nugget is confirmed present,
                        // so the buy click deterministically opens the confirm window;
                        // if it isn't open in time the Confirm Purchase handler clicks
                        // when it actually opens.
                        let next_wid = next_container_id(window_id);
                        info!("[AH] Fast-path skip: pre-clicking confirm slot 11 on window {} (same burst)", next_wid);
                        // Only claim the pre-click happened if the spacing floor let it
                        // out; otherwise the Confirm Purchase handler must click itself.
                        let pre_clicked = send_raw_click(&fast_bot, next_wid, 11);
                        fast_state
                            .skip_click_sent
                            .store(pre_clicked, Ordering::Relaxed);
                    } else {
                        info!("[AH] Fast-path: gold_nugget confirmed — buy click sent");
                    }
                });
            }
        }
        CommandType::BazaarBuyOrder {
            item_name,
            item_tag,
            amount,
            price_per_unit,
        } => {
            // Abort immediately if at the bazaar order limit — no point opening
            // the GUI only to have the order rejected.
            if state.bazaar_at_limit.load(Ordering::Relaxed) {
                warn!(
                    "[Bazaar] Skipping BUY order for \"{}\" — already at bazaar order limit",
                    item_name
                );
                return;
            }
            // Store order context so window/sign handlers can use it
            *state.bazaar_item_name.write() = item_name.clone();
            *state.bazaar_amount.write() = *amount;
            *state.bazaar_price_per_unit.write() = *price_per_unit;
            *state.bazaar_is_buy_order.write() = true;
            *state.bazaar_step.write() = BazaarStep::Initial;

            // Use itemTag when available (skips search results page), else the
            // title-cased itemName without colour codes.
            let cmd = format!(
                "/bz {}",
                crate::utils::bazaar_search_term(item_name, item_tag.as_deref())
            );
            info!("Sending bazaar buy order command: {}", cmd);
            send_chat_command(bot, &cmd);
            *state.bot_state.write() = BotState::Bazaar;
        }
        CommandType::BazaarSellOrder {
            item_name,
            item_tag,
            amount,
            price_per_unit,
        } => {
            // Do NOT abort SELL orders when at the bazaar order limit.
            // The server may reject the order, but it's better to try
            // (the limit flag may be stale) than to silently drop a sell
            // recommendation that would have freed inventory space.
            if state.bazaar_at_limit.load(Ordering::Relaxed) {
                info!("[Bazaar] Attempting SELL order for \"{}\" despite at_limit flag (sell orders are critical)", item_name);
            }
            // Store order context so window/sign handlers can use it
            *state.bazaar_item_name.write() = item_name.clone();
            *state.bazaar_amount.write() = *amount;
            *state.bazaar_price_per_unit.write() = *price_per_unit;
            *state.bazaar_is_buy_order.write() = false;
            *state.bazaar_step.write() = BazaarStep::Initial;

            // Use itemTag when available, else the title-cased itemName without
            // colour codes.
            let cmd = format!(
                "/bz {}",
                crate::utils::bazaar_search_term(item_name, item_tag.as_deref())
            );
            info!("Sending bazaar sell order command: {}", cmd);
            send_chat_command(bot, &cmd);
            *state.bot_state.write() = BotState::Bazaar;
        }
        // Advanced command types (matching TypeScript BAF.ts)
        CommandType::ClickSlot { slot } => {
            info!("Clicking slot {}", slot);
            // TypeScript: clicks slot in current window after checking trade display
            // For tradeResponse, TypeScript checks if window contains "Deal!" or "Warning!"
            // and waits before clicking to ensure trade window is fully loaded
            tokio::time::sleep(tokio::time::Duration::from_millis(TRADE_RESPONSE_DELAY_MS)).await;
            let window_id = *state.last_window_id.read();
            if window_id > 0 {
                click_window_slot(bot, &state.last_window_id, window_id, *slot).await;
            } else {
                warn!("No window open (window_id=0), cannot click slot {}", slot);
            }
        }
        CommandType::SwapProfile { profile_name } => {
            info!("Swapping to profile: {}", profile_name);
            // TypeScript: sends /profiles command and clicks on profile
            send_chat_command(bot, "/profiles");
            // TODO: Implement profile selection from menu when window opens
            warn!("SwapProfile implementation incomplete - needs window interaction");
        }
        CommandType::AcceptTrade { player_name } => {
            info!("Accepting trade with player: {}", player_name);
            // TypeScript: sends /trade <player> command
            send_chat_command(bot, &format!("/trade {}", player_name));
            // TODO: Implement trade window handling
            warn!("AcceptTrade implementation incomplete - needs trade window handling");
        }
        CommandType::SellToAuction {
            item_name,
            starting_bid,
            duration_hours,
            item_slot,
            item_id,
            priced_count,
        } => {
            info!(
                "Creating auction: {} at {} coins for {} hours (priced for {}x)",
                item_name, starting_bid, duration_hours, priced_count
            );
            // Store context for window/sign handlers (matches TypeScript sellHandler.ts)
            *state.auction_item_name.write() = item_name.clone();
            *state.auction_starting_bid.write() = *starting_bid;
            *state.auction_priced_count.write() = (*priced_count).max(1);
            *state.auction_duration_hours.write() = *duration_hours;
            *state.auction_item_slot.write() = *item_slot;
            *state.auction_item_id.write() = item_id.clone();
            *state.auction_step.write() = AuctionStep::Initial;
            state.auction_sell_aborted.store(false, Ordering::Relaxed);
            // NOTE: Do NOT reset auction_stuck_item_retries here.  If a previous
            // SellToAuction hit "You already have an item in the auction slot!" and
            // the 5-second GUI watchdog auto-closed the window (setting state to Idle),
            // the command queue dispatches a new SellToAuction which would reset the
            // counter, creating an infinite "attempt 1/3" loop.  The counter is
            // instead reset when a listing actually succeeds ("BIN Auction started")
            // or when the auction_slot_blocked flag is cleared.
            // Open auction house — window handler takes over from here
            send_chat_command(bot, "/ah");
            *state.bot_state.write() = BotState::Selling;
        }
        CommandType::ClaimSoldItem => {
            *state.claiming_purchased.write() = false;
            let uuid = state
                .claim_sold_uuid_queue
                .write()
                .pop_front()
                .or_else(|| state.claim_sold_uuid.write().take());
            if let Some(uuid) = uuid {
                info!("Claiming sold item via direct /viewauction {}", uuid);
                send_chat_command(bot, &format!("/viewauction {}", uuid));
            } else {
                info!("Claiming sold items via /ah");
                send_chat_command(bot, "/ah");
            }
            *state.bot_state.write() = BotState::ClaimingSold;
        }
        CommandType::ClaimPurchasedItem => {
            *state.claiming_purchased.write() = true;
            *state.claim_sold_uuid.write() = None;
            state.claim_sold_uuid_queue.write().clear();
            info!("Claiming purchased item via /ah");
            send_chat_command(bot, "/ah");
            *state.bot_state.write() = BotState::ClaimingPurchased;
        }
        CommandType::CheckCookie => {
            let auto_cookie_hours = *state.auto_cookie_hours.read();
            if auto_cookie_hours == 0 {
                debug!("[Cookie] AUTO_COOKIE disabled — skipping check");
                return;
            }
            info!("[Cookie] Checking booster cookie status via /sbmenu...");
            *state.cookie_time_secs.write() = 0;
            *state.cookie_step.write() = CookieStep::Initial;
            send_chat_command(bot, "/sbmenu");
            *state.bot_state.write() = BotState::CheckingCookie;
        }
        CommandType::ManageOrders {
            cancel_open,
            target_item,
        } => {
            let mode = if *cancel_open {
                "startup (cancel+collect)"
            } else {
                "collect-only"
            };
            info!("[ManageOrders] Triggered ({}) — opening /bz", mode);
            if let Some(target) = target_item {
                let side = if target.is_buy { "BUY" } else { "SELL" };
                match target.price_per_unit {
                    Some(price) => info!(
                        "[ManageOrders] Targeting specific order: {} ({}) @ {:.1}",
                        target.item_name, side, price
                    ),
                    None => info!(
                        "[ManageOrders] Targeting specific order: {} ({})",
                        target.item_name, side
                    ),
                }
            }
            *state.manage_orders_cancelled.write() = 0;
            // NOTE: inventory_full is intentionally NOT cleared here.  Clearing
            // it caused a tight loop where ManageOrders would reset the flag,
            // try to collect a BUY order, fail ("no space"), re-set the flag,
            // and repeat every cycle.  The flag is now cleared only by:
            //   1. The periodic order-check timer (after a 90 s cooldown).
            //   2. InstaSell completion.
            // This lets ManageOrders skip BUY orders when the flag is set while
            // still collecting SELL orders (which yield coins, not items).
            state
                .manage_orders_cancel_open
                .store(*cancel_open, Ordering::Relaxed);
            *state.manage_orders_target_item.write() = target_item.clone();
            state.manage_orders_processed.write().clear();
            // Do NOT clear order_cancel_failures here — let failures accumulate
            // across ManageOrders cycles so MAX_CANCEL_RETRIES actually works.
            // The counter is only cleared on login/reconnect (Login event handler).
            // Set an internal deadline so the handler can bail out cleanly
            // (closing windows) instead of burning through the external timeout.
            // Only processes ONE order per cycle, so 10s is plenty.
            *state.manage_orders_deadline.write() =
                Some(tokio::time::Instant::now() + tokio::time::Duration::from_secs(10));
            send_chat_command(bot, "/bz");
            *state.bot_state.write() = BotState::ManagingOrders;

            // Safety: if no window opens within 5 seconds (e.g. chat throttle,
            // server lag), retry /bz once.  If still no window after another 5 s,
            // give up and return to Idle so the queue isn't blocked for 60 s.
            //
            // `last_window_id` now means "container open right now" (it is zeroed on
            // every close), so `> 0` is a direct read of "the /bz window is up and the
            // handler is working".  The previous version compared against the id
            // captured before `/bz` was sent, which under the new semantics cannot
            // distinguish "no window opened" from "a window opened and closed".  The
            // handler finishing fast is already covered by the state check above:
            // it leaves `ManagingOrders`, so no spurious retry is sent.
            {
                let retry_state = state.bot_state.clone();
                let retry_wid = state.last_window_id.clone();
                let retry_bot = bot.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                    if *retry_state.read() != BotState::ManagingOrders {
                        return;
                    }
                    if *retry_wid.read() > 0 {
                        return;
                    } // window open, handler working
                    warn!("[ManageOrders] No window after 5 s — retrying /bz");
                    send_chat_command(&retry_bot, "/bz");

                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                    if *retry_state.read() != BotState::ManagingOrders {
                        return;
                    }
                    if *retry_wid.read() > 0 {
                        return;
                    }
                    warn!("[ManageOrders] Still no window after retry — forcing Idle");
                    *retry_state.write() = BotState::Idle;
                });
            }
        }
        CommandType::DiscoverOrders | CommandType::ExecuteOrders => {
            info!(
                "Command type not yet fully implemented in execute_command: {:?}",
                command.command_type
            );
        }
        CommandType::CancelAuction {
            item_name,
            starting_bid,
        } => {
            info!(
                "[CancelAuction] Cancelling auction: {} (bid: {})",
                item_name, starting_bid
            );
            *state.cancel_auction_item_name.write() = item_name.clone();
            *state.cancel_auction_starting_bid.write() = *starting_bid;
            *state.cancel_auction_relist.write() = None;
            *state.cancel_auction_inventory_baseline.write() = None;
            send_chat_command(bot, "/ah");
            *state.bot_state.write() = BotState::CancellingAuction;
        }
        CommandType::RelistAuction { spec } => {
            if spec.old_starting_bid == 0 {
                warn!(
                    "[RelistAuction] Refusing relist for '{}' without the active listing price",
                    spec.item_name
                );
                return;
            }
            info!(
                "[RelistAuction] Cancelling '{}' @ {} to relist @ {} ({}h)",
                spec.item_name, spec.old_starting_bid, spec.new_starting_bid, spec.duration_hours
            );
            *state.cancel_auction_item_name.write() = spec.item_name.clone();
            *state.cancel_auction_starting_bid.write() = spec.old_starting_bid as i64;
            *state.cancel_auction_relist.write() = Some(spec.clone());
            let baseline = state
                .cached_inventory_json
                .read()
                .as_deref()
                .map(|j| inventory_matching_item_count(j, &spec.item_name))
                .unwrap_or(0);
            *state.cancel_auction_inventory_baseline.write() = Some(baseline);
            send_chat_command(bot, "/ah");
            *state.bot_state.write() = BotState::CancellingAuction;
        }
        CommandType::SellInventoryBz => {
            info!("[SellInventoryBz] Opening /bz to sell inventory instantly");
            *state.bazaar_step.write() = BazaarStep::Initial;
            send_chat_command(bot, "/bz");
            *state.bot_state.write() = BotState::SellingInventoryBz;
        }
        CommandType::GoToIsland => {
            // Return home — friend's island (/visit + island entry) when visitfriend
            // is active, else the bot's own island (/is).
            go_to_island(bot, &state.last_window_id).await;
        }
    }
}

/// During the final confirmation wait, the server can replace the dialog
/// with the newly listed auction. Never close an unrelated replacement.
fn listing_close_target(handlers: &BotEventHandlers, confirm: u8, live: Option<i32>) -> Option<u8> {
    let id = handlers.current_window_id()?;
    if id == 0 || live != Some(i32::from(id)) {
        return None;
    }
    if id == confirm {
        return Some(id);
    }
    let title = handlers.current_window_title()?;
    (id == next_container_id(confirm)
        && BotEventHandlers::remove_color_codes(&title).trim() == "BIN Auction View")
        .then_some(id)
}

/// Handle window interactions based on bot state and window title
async fn handle_window_interaction(
    bot: &Client,
    state: &BotClientState,
    window_id: u8,
    window_title: &str,
) {
    // Cache auction data whenever "My Auctions" / "Manage Auctions" opens,
    // regardless of bot state, so the web panel always has fresh data.
    if is_my_auctions_window_title(window_title) {
        // Give ContainerSetContent a moment to arrive
        tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
        let menu = bot.menu().expect("client inventory unavailable");
        let slots = menu.slots();
        build_cached_my_auctions_json(&slots, state);
    }

    let mut bot_state = *state.bot_state.read();

    // Auto-buy: if a BIN Auction View opens while the bot is idle right after the
    // operator ran `/viewauction <uuid>` by hand (panel, console, COFL execute),
    // promote to Purchasing so the standard buy flow below runs on it.
    //
    // Being Idle is not enough on its own. On 2026-12-01 a claim clicked an
    // expired auction, COFL's countdown dropped the bot to Idle 52 ms later, and
    // the claim's own auction view opened while Idle and was "bought": slot 31
    // collected the item, and the skip pre-click went to a confirm window that
    // never opened. A 30-day Watchdog ban followed. So the view must follow a
    // hand-sent `/viewauction`, and the arm is used up by the first view.
    let is_auction_view =
        window_title.contains("BIN Auction View") || window_title.contains("Auction View");
    let manual_view = is_auction_view
        && matches!(bot_state, BotState::Idle | BotState::GracePeriod)
        && !is_my_auctions_window_title(window_title)
        && manual_viewauction_armed(
            state.manual_viewauction_at.write().take(),
            std::time::Instant::now(),
        );
    if is_auction_view
        && matches!(bot_state, BotState::Idle | BotState::GracePeriod)
        && !manual_view
    {
        warn!(
            "[AH] '{}' (window {}) opened while {:?} without a /viewauction asking for it, leaving it alone",
            window_title, window_id, bot_state
        );
    }
    if manual_view {
        info!(
            "[AH] Auto-buy: '{}' opened while {:?} — running buy flow on manually-opened auction",
            window_title, bot_state
        );
        *state.bot_state.write() = BotState::Purchasing;
        // No flip context for a manual open: clear stale timing/purchaseAt so the
        // buy flow treats it as a fresh, untimed purchase (bed timing falls back to
        // the bed's own displayed grace time).
        *state.purchase_start_time.write() = None;
        *state.pending_purchase_at_ms.write() = None;
        *state.last_buy_via_bed.write() = None;
        *state.last_buy_escrow_at_ms.write() = None;
        *state.last_buy_speed_ms.write() = None;
        state.fast_buy_clicked.store(false, Ordering::Relaxed);
        state.escrow_seen.store(false, Ordering::Relaxed);
        state.skip_click_sent.store(false, Ordering::Relaxed);
        reset_bed_skip_before_purchase();
        bot_state = BotState::Purchasing;
    }

    match bot_state {
        BotState::Purchasing => {
            if window_title.contains("BIN Auction View") || window_title.contains("Auction View") {
                // Mark when the BIN Auction View opened (buy-speed start). Only
                // set if the fast-path observer didn't already record it.
                {
                    let mut w = state.bin_view_open_time.write();
                    if w.is_none() {
                        *w = Some(std::time::Instant::now());
                    }
                }

                // Log the time from /viewauction to the spawned task
                // actually starting.  The delta between this and the
                // OpenScreen handler log shows the tokio::spawn overhead
                // (typically <1 ms unless the runtime is saturated).
                if let Some(t0) = *state.purchase_start_time.read() {
                    info!(
                        "[Timing] /viewauction → interaction handler started: {:.1}ms",
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }

                // ---- Wait for slot 31 before clicking (ANTI-CHEAT GATE) ----
                // Do NOT click slot 31 or send skip-click until we know what
                // item the server placed there.  Clicking on a non-interactive
                // item (e.g. feather = loading placeholder) is an "impossible
                // action" that can trigger Hypixel anti-cheat.  The buy-click
                // and skip-click are sent AFTER gold_nugget is confirmed.
                //
                // The PacketAcceleratorPlugin fires slot_data_notify earlier
                // (during ECS apply_deferred rather than via Event::Packet),
                // which makes this loop exit ~20-70ms sooner on busy servers.
                // This is safe because the gold_nugget check still runs before
                // ANY click is sent — the accelerator just detects the server's
                // ContainerSetContent packet faster, not before it arrives.
                //
                // Wait for ContainerSetContent / ContainerSetSlot to populate
                // slot 31.  Uses a Notify that fires instantly when the packet
                // arrives instead of polling every 10ms.
                let slot_31_kind = {
                    // Wait up to 1.5s for ContainerSetContent. 500ms left slow
                    // windows (contents at ~1.1-2.5s) with slot 31 still "air",
                    // so this handler exited and the GUI watchdog held the window
                    // open for 5s before closing. Waiting longer catches the
                    // content; if it still never arrives the empty-window branch
                    // below closes immediately instead of sitting for 5s.
                    let poll_deadline =
                        tokio::time::Instant::now() + tokio::time::Duration::from_millis(1500);
                    let mut kind;
                    loop {
                        // Register the Notify listener BEFORE reading slots.
                        // notify_waiters() drops the notification when no task
                        // is waiting, so if ContainerSetContent fires between
                        // the slot read and the select! below, the notification
                        // would be lost and we'd stall for the full 500ms
                        // deadline.  Registering first guarantees we capture it.
                        let notified = state.slot_data_notify.notified();

                        let menu = bot.menu().expect("client inventory unavailable");
                        let slots = menu.slots();
                        kind = slots
                            .get(31)
                            .map(|s| {
                                if s.is_empty() {
                                    "air".to_string()
                                } else {
                                    s.kind().to_string().to_lowercase()
                                }
                            })
                            .unwrap_or_else(|| "air".to_string());
                        if kind != "air" || tokio::time::Instant::now() >= poll_deadline {
                            break;
                        }
                        let remaining = poll_deadline - tokio::time::Instant::now();
                        tokio::select! {
                            _ = notified => {}
                            _ = tokio::time::sleep(remaining) => {}
                        }
                    }
                    kind
                };

                // Log when slot 31 data is ready — the delta between this
                // and the interaction handler start shows how long we waited
                // for ContainerSetContent / ContainerSetSlot.  When the
                // server sends both OpenScreen and ContainerSetContent in the
                // same TCP segment this is ~0 ms; otherwise it is one extra
                // ECS cycle (~3.3 ms at 300 fps).
                if let Some(t0) = *state.purchase_start_time.read() {
                    info!(
                        "[Timing] /viewauction → slot 31 ready ({}): {:.1}ms",
                        slot_31_kind,
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }

                if slot_31_kind.contains("bed") {
                    // Bed = auction is still in grace period. Remember that this
                    // purchase was won via bed timing so the webhook can label it.
                    *state.last_buy_via_bed.write() = Some(true);
                    // Bed = auction is still in grace period.
                    // No buy-click or skip-click was sent (we waited for
                    // confirmation first).  The bed-spam loop below
                    // repeatedly clicks slot 31 until the grace period ends
                    // and the item becomes purchasable (gold_nugget appears).
                    // Signal the 5-second GUI watchdog to leave this window open.
                    state.bed_timing_active.store(true, Ordering::Relaxed);

                    // Bed-timing fires a tight 20ms burst (like TPM) starting
                    // bed_pre_click_ms (~30ms) before COFL's purchaseAt, so a click
                    // brackets the exact grace-period→buyable transition. Hypixel
                    // throttles window clicks to ~5 per 500ms, so the burst is capped
                    // to that budget (CLICK_BUDGET / CLICK_WINDOW) — 5 clicks across
                    // ~100ms land right on the deadline without tripping the throttle.
                    //
                    // These clicks land under one client tick apart, which a vanilla
                    // client cannot emit. Left as-is on purpose: the win rate is the
                    // product, `click_gate` counts them, and `BAF_CLICK_GAP_MS` is the
                    // knob if the measurement ever justifies paying for it.
                    const BED_TIMING_CLICK_INTERVAL_MS: u64 = 20;
                    const BED_WAIT_POLL_MS: u64 = 20;
                    const MAX_FAILED_CLICKS: usize = 5;
                    const CLICK_BUDGET: usize = 5;
                    const CLICK_WINDOW: tokio::time::Duration =
                        tokio::time::Duration::from_millis(500);
                    let click_interval_ms = if state.bedtiming {
                        BED_TIMING_CLICK_INTERVAL_MS
                    } else {
                        state.bed_spam_click_delay.max(1)
                    };
                    // Bed skip's pair, while it is still to come.
                    let mut bed_skip_plan: Option<BedSkipPlan> = None;
                    // Bed skip's pair after its Confirm went out, until Hypixel
                    // has had time to take it.
                    let mut bed_skip_sent: Option<BedSkipSent> = None;

                    if state.bedtiming {
                        // Bedtiming mode: use COFL purchaseAt timing for bed auctions.
                        // Lead the first click by the real connection latency so the
                        // click *arrives* at Hypixel right as the grace period ends.
                        // Prefer the live game-connection RTT (measured via F3+3
                        // ping, includes the proxy hop); fall back to the SLP figure,
                        // then to the configured static lead. Clicking early on a bed
                        // is safe (the item just isn't buyable yet) whereas clicking
                        // late misses it.
                        // Ping-adaptive lead is operator-gated: only lead by the
                        // measured RTT when the backend has enabled it for this
                        // instance; otherwise use the static configured lead.
                        let pre_click_lead_ms = if crate::hypixel_ping::adaptive_bed_enabled() {
                            match crate::hypixel_ping::best_ping_ms() {
                                Some(ping) => ping + 20,
                                None => state.bed_pre_click_ms,
                            }
                        } else {
                            state.bed_pre_click_ms
                        };
                        // Signed ms from now until COFL's purchaseAt.
                        let planned_at = Reading::now();
                        let purchase_at_in_ms: Option<i64> = state
                            .pending_purchase_at_ms
                            .read()
                            .and_then(|purchase_at_ms| {
                                let now_ms = planned_at
                                    .wall
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .ok()
                                    .map(|d| d.as_millis() as i64)?;
                                purchase_at_ms.checked_sub(now_ms)
                            });
                        // Only the millisecond purchaseAt can aim a Confirm click; the
                        // bed's own "M:SS" countdown fallback below is whole seconds.
                        if state.bed_skip {
                            bed_skip_plan = plan_bed_skip(bot, purchase_at_in_ms, planned_at);
                        }
                        // Convert to a remaining-ms delta.
                        let remaining_ms_from_purchase_at = purchase_at_in_ms
                            .and_then(|diff| if diff <= 0 { None } else { Some(diff as u64) })
                            // Fallback: COFL's `flip` message almost never carries a
                            // `purchaseAt`, so without this the bed branch has NO timing
                            // signal and degrades to reactive clicking (which loses the
                            // grace-end race by ~1 RTT). Read the countdown straight off
                            // the bed item Hypixel placed in slot 31 — it renders the
                            // remaining grace as "M:SS" in the item name/lore.
                            .or_else(|| {
                                let menu = bot.menu().expect("client inventory unavailable");
                                let slots = menu.slots();
                                let secs = slots.get(31).and_then(parse_bed_remaining_secs)?;
                                info!("[AH] Bed timing: no COFL purchaseAt — using bed's own countdown ({}s remaining)", secs);
                                Some(secs.saturating_mul(1000))
                            });

                        if let Some(remaining_ms) = remaining_ms_from_purchase_at {
                            let wait_ms = remaining_ms.saturating_sub(pre_click_lead_ms);
                            if wait_ms > 0 {
                                info!("[AH] Bed timing: purchaseAt in {}ms — waiting {}ms, then clicking at {}ms intervals (lead: {}ms)",
                                    remaining_ms, wait_ms, click_interval_ms, pre_click_lead_ms);
                                let wait_deadline = tokio::time::Instant::now()
                                    + tokio::time::Duration::from_millis(wait_ms);
                                loop {
                                    if tokio::time::Instant::now() >= wait_deadline {
                                        break;
                                    }
                                    let kind_now = {
                                        let menu =
                                            bot.menu().expect("client inventory unavailable");
                                        let slots = menu.slots();
                                        slots
                                            .get(31)
                                            .map(|s| {
                                                if s.is_empty() {
                                                    "air".to_string()
                                                } else {
                                                    s.kind().to_string().to_lowercase()
                                                }
                                            })
                                            .unwrap_or_else(|| "air".to_string())
                                    };
                                    if !kind_now.contains("bed") {
                                        break;
                                    }
                                    tokio::time::sleep(tokio::time::Duration::from_millis(
                                        BED_WAIT_POLL_MS,
                                    ))
                                    .await;
                                }
                                info!(
                                    "[AH] Bed timing: entering rapid-click phase ({}ms interval)",
                                    click_interval_ms
                                );
                            } else {
                                info!("[AH] Bed timing: purchaseAt imminent — starting clicks at {}ms interval", click_interval_ms);
                            }
                        } else {
                            info!("[AH] Bed timing: no purchaseAt — starting immediate bed spam at {}ms interval", click_interval_ms);
                        }
                    } else {
                        // Default mode: simple immediate bed spam at bed_spam_click_delay.
                        info!(
                            "[AH] Bed detected in slot 31 — starting bed spam at {}ms interval",
                            click_interval_ms
                        );
                    }

                    let bed_deadline =
                        tokio::time::Instant::now() + tokio::time::Duration::from_secs(70);
                    let mut failed_clicks: usize = 0;
                    // Poll the slot state frequently (a cheap local ECS read) so the
                    // bed → gold_nugget transition is caught within DETECT_POLL_MS,
                    // while bed pre-clicks stay rate-limited to click_interval_ms so we
                    // never exceed Hypixel's packet limit. Faster detection = the buy
                    // click lands sooner, without sending any extra packets.
                    const DETECT_POLL_MS: u64 = 5;
                    let mut last_bed_click: Option<tokio::time::Instant> = None;
                    // Timestamps of recent bed pre-clicks, used to enforce the
                    // ~5-clicks-per-500ms throttle budget.
                    let mut recent_clicks: std::collections::VecDeque<tokio::time::Instant> =
                        std::collections::VecDeque::with_capacity(CLICK_BUDGET);
                    // Buy clicks sent for this purchase, so a grace-period reply
                    // can be told from one sent after bed skip's pair.
                    let mut bed_buys_sent: u32 = 0;
                    BED_SKIP_GRACE_REPLIES.store(0, Ordering::Relaxed);
                    loop {
                        if tokio::time::Instant::now() >= bed_deadline {
                            warn!("[AH] Bed timing: grace period did not end — giving up");
                            state.bed_timing_active.store(false, Ordering::Relaxed);
                            send_raw_close(bot, window_id, &state.handlers);
                            *state.bot_state.write() = BotState::Idle;
                            return;
                        }

                        // One snapshot of the open container id and its slot 31.
                        // azalea swaps the menu the moment OpenScreen arrives,
                        // before this handler's own window tracking catches up,
                        // so slot 31 alone cannot tell "auction view emptied"
                        // from "a different window is open now".
                        let (open_id, current_kind) = open_menu_slot_kind(bot, 31)
                            .unwrap_or((window_id as i32, "air".to_string()));

                        match bed_window_change(open_id, window_id) {
                            Some(BedWindowChange::Replaced) => {
                                // A bed click landed after the grace period and the
                                // server opened Confirm Purchase straight away. That
                                // window is the buy: leave it, and the bot state, to
                                // the Confirm Purchase handler. Closing window 9 here
                                // made Hypixel close Confirm Purchase and lost the
                                // flip.
                                info!(
                                    "[AH] Bed timing: window {} opened over {} — handing off to Confirm Purchase",
                                    open_id, window_id
                                );
                                state.bed_timing_active.store(false, Ordering::Relaxed);
                                return;
                            }
                            Some(BedWindowChange::Closed) => {
                                // The server closed it. Nothing to close back.
                                info!("[AH] Bed timing: server closed window {}", window_id);
                                state.bed_timing_active.store(false, Ordering::Relaxed);
                                *state.bot_state.write() = BotState::Idle;
                                return;
                            }
                            None => {}
                        }

                        if current_kind == "air" || current_kind.contains("air") {
                            info!("[AH] Bed timing: window closed");
                            state.bed_timing_active.store(false, Ordering::Relaxed);
                            send_raw_close(bot, window_id, &state.handlers);
                            *state.bot_state.write() = BotState::Idle;
                            return;
                        } else if current_kind.contains("gold_nugget") {
                            info!("[AH] Bed timing: gold_nugget appeared, clicking slot 31");
                            state.bed_timing_active.store(false, Ordering::Relaxed);
                            if *state.last_window_id.read() == window_id {
                                send_raw_click(bot, window_id, 31);
                            }
                            break;
                        } else if current_kind.contains("potato") {
                            warn!("[AH] Bed timing: potato detected — auction not purchasable, closing");
                            let _ = state.event_tx.send(BotEvent::ChatMessage(
                                "\u{00A7}f[\u{00A7}4BAF\u{00A7}f]: \u{00A7}cAuction already bought by someone else".to_string()
                            ));
                            state.bed_timing_active.store(false, Ordering::Relaxed);
                            send_raw_close(bot, window_id, &state.handlers);
                            *state.bot_state.write() = BotState::Idle;
                            return;
                        } else if current_kind.contains("bed") {
                            if state.bedtiming {
                                let now = tokio::time::Instant::now();
                                // Drop click timestamps older than the throttle window.
                                while recent_clicks
                                    .front()
                                    .is_some_and(|t| now.duration_since(*t) >= CLICK_WINDOW)
                                {
                                    recent_clicks.pop_front();
                                }
                                // Bed skip: the bed still being up this long after the
                                // pair means the pair reached Hypixel before the lift, and
                                // its Confirm went to a window that never opened.
                                // `skip_click_sent` stays set: if this view is bought after
                                // all, the Confirm Purchase handler then waits for the
                                // escrow message instead of risking a second escrow.
                                if let Some(sent) = bed_skip_sent.take_if(|s| now >= s.settle_until)
                                {
                                    trip_bed_skip(
                                        state,
                                        &format!(
                                            "bed still up after the pair, its Confirm went to window {} which never opened",
                                            sent.confirm_window
                                        ),
                                    );
                                }
                                let due = bed_skip_plan.take_if(|p| now >= p.send_at);
                                let mut buy_only = due.is_none();
                                if let Some(plan) = due {
                                    // One pair, sent no matter how it goes: later bed clicks
                                    // are Buy-only.
                                    if recent_clicks.len() + 2 > CLICK_BUDGET {
                                        info!("[AH] Bed skip: no click budget left for the pair, Buy clicks only");
                                    } else if *state.last_window_id.read() == window_id {
                                        // No threshold from a pair that did not send.
                                        BED_SKIP_PAIR_BUY_NTH.store(0, Ordering::Relaxed);
                                        match send_bed_skip_pair(bot, state, window_id, plan) {
                                            PairOutcome::ClockRejected => {
                                                warn!("[AH] Bed skip: clock check changed during the wait, using normal bed timing");
                                                buy_only = true;
                                            }
                                            PairOutcome::Attempted { buy_sent, confirm_sent } => {
                                                if buy_sent {
                                                    last_bed_click = Some(now);
                                                    recent_clicks.push_back(now);
                                                    bed_buys_sent += 1;
                                                }
                                                if confirm_sent {
                                                    recent_clicks.push_back(now);
                                                    let confirm_window = next_container_id(window_id);
                                                    // Only the Nth reply on can be the
                                                    // pair's Buy (or a click after it);
                                                    // the N-1 before it are not.
                                                    BED_SKIP_PAIR_BUY_NTH
                                                        .store(bed_buys_sent, Ordering::Release);
                                                    info!(
                                                        "[AH] Bed skip: Buy + Confirm pair sent (confirm on window {})",
                                                        confirm_window
                                                    );
                                                    bed_skip_sent = Some(BedSkipSent {
                                                        settle_until: bed_skip_settle_after_send(
                                                            now,
                                                        ),
                                                        confirm_window,
                                                    });
                                                } else {
                                                    // BED_SKIP_PAIR is unset, so the
                                                    // handler clicks this window itself.
                                                    info!("[AH] Bed skip: the Confirm pre-click did not go out, Confirm Purchase will click it");
                                                }
                                            }
                                            PairOutcome::ViewChanged => debug!(
                                                "[AH] Bed skip: view {} no longer open, pair not sent",
                                                window_id
                                            ),
                                        }
                                    }
                                }
                                if buy_only {
                                    // Fire at the 20ms burst cadence, but only while we still
                                    // have throttle budget left in the current 500ms window,
                                    // keeping two clicks of it for a bed skip pair to come.
                                    let reserved = if bed_skip_plan.is_some() { 2 } else { 0 };
                                    let cadence_ok = last_bed_click.is_none_or(|t| {
                                        now.duration_since(t)
                                            >= tokio::time::Duration::from_millis(click_interval_ms)
                                    });
                                    let budget_ok = recent_clicks.len() + reserved < CLICK_BUDGET;
                                    if cadence_ok && budget_ok {
                                        debug!("[AH] Bed timing: grace period active, pre-clicking slot 31");
                                        if *state.last_window_id.read() == window_id
                                            && send_raw_click(bot, window_id, 31)
                                        {
                                            bed_buys_sent += 1;
                                        }
                                        last_bed_click = Some(now);
                                        recent_clicks.push_back(now);
                                    }
                                }
                            } else {
                                debug!(
                                    "[AH] Bed timing: grace period active, waiting for gold_nugget"
                                );
                            }
                        } else {
                            failed_clicks += 1;
                            debug!(
                                "[AH] Bed timing: slot 31 = {} (failed {}/{})",
                                current_kind, failed_clicks, MAX_FAILED_CLICKS
                            );
                            if failed_clicks >= MAX_FAILED_CLICKS {
                                warn!(
                                    "[AH] Bed timing: stopped after {} unexpected slot states",
                                    failed_clicks
                                );
                                state.bed_timing_active.store(false, Ordering::Relaxed);
                                send_raw_close(bot, window_id, &state.handlers);
                                *state.bot_state.write() = BotState::Idle;
                                return;
                            }
                        }
                        // Wake for a bed skip pair on time, not up to one poll late.
                        let now = tokio::time::Instant::now();
                        let poll_until = now + tokio::time::Duration::from_millis(DETECT_POLL_MS);
                        let wake_at = match bed_skip_plan {
                            Some(p) if p.send_at > now => p.send_at.min(poll_until),
                            _ => poll_until,
                        };
                        tokio::time::sleep_until(wake_at).await;
                    }
                } else if slot_31_kind.contains("gold_nugget") {
                    // ---- Buyable auction (SAFE: gold_nugget confirmed) ----
                    // Claim the buy click atomically. The fast-path task (spawned
                    // in execute_command, triggered by the ECS observer) claims the
                    // same flag before it clicks, so exactly one of the two paths
                    // sends the buy click and the skip pre-click.
                    if state.fast_buy_clicked.swap(true, Ordering::AcqRel) {
                        info!(
                            "[AH] Fast-path already sent buy click — skipping Event::Packet click"
                        );
                    } else {
                        // Fallback: fast path did not fire (e.g. window was not
                        // BIN Auction View, or the observer didn't trigger).
                        // slot 31 is confirmed gold_nugget — the real buy button
                        // is there — so click it immediately.
                        if let Some(t0) = *state.purchase_start_time.read() {
                            info!(
                                "[Timing] /viewauction → buy click sent (fallback): {:.1}ms",
                                t0.elapsed().as_secs_f64() * 1000.0
                            );
                        }
                        // Buy click on the confirmed window/slot 31.
                        send_raw_click(bot, window_id, 31);

                        // No skip pre-click on this path. A gold_nugget in slot 31
                        // does not promise a confirm window: on your own auction it
                        // is "Collect", which closes the view instead, and a sold-out
                        // auction closes it too. The pre-click then lands in a
                        // container that never existed, the click that preceded the
                        // 2026-12-01 Watchdog ban. The Confirm Purchase handler
                        // clicks slot 11 once the window really opens.
                        state.skip_click_sent.store(false, Ordering::Relaxed);
                        info!("[AH] gold_nugget confirmed — buy click sent (fallback)");
                    }
                } else if !slot_31_kind.contains("air") {
                    // ---- Non-buyable auction ----
                    // Slot 31 is a non-purchasable item placed by the server:
                    // feather = auction not available / cannot be purchased,
                    // potato = already bought by someone else,
                    // poisonous_potato = can't afford,
                    // stained_glass_pane = edge case.
                    // No clicks were sent (we waited for confirmation first),
                    // so just close the window cleanly.
                    // Use write lock for atomic check-and-set to prevent a
                    // double-close race with the terminal-failure chat handler.
                    let should_close = {
                        let mut bs = state.bot_state.write();
                        if *bs == BotState::Purchasing {
                            *bs = BotState::Idle;
                            true
                        } else {
                            false
                        }
                    };
                    if should_close {
                        let msg = if slot_31_kind.contains("poisonous_potato") {
                            "\u{00A7}f[\u{00A7}4BAF\u{00A7}f]: \u{00A7}cCan't afford auction"
                        } else if slot_31_kind.contains("potato") {
                            "\u{00A7}f[\u{00A7}4BAF\u{00A7}f]: \u{00A7}cAuction already bought by someone else"
                        } else if slot_31_kind.contains("feather") {
                            "\u{00A7}f[\u{00A7}4BAF\u{00A7}f]: \u{00A7}cAuction no longer available"
                        } else {
                            "\u{00A7}f[\u{00A7}4BAF\u{00A7}f]: \u{00A7}cAuction not purchasable"
                        };
                        warn!(
                            "[AH] Slot 31 = {} — auction not purchasable, closing window",
                            slot_31_kind
                        );
                        let _ = state.event_tx.send(BotEvent::ChatMessage(msg.to_string()));
                        *state.purchase_start_time.write() = None;
                        *state.pending_purchase_at_ms.write() = None;
                        clear_pending_purchases(state);
                        send_raw_close(bot, window_id, &state.handlers);
                    }
                } else {
                    // air = slot 31 never populated within the poll deadline.
                    // Nothing was clicked, so close the empty view ourselves
                    // rather than leaving it to the 5s GUI watchdog.
                    let should_close = {
                        let mut bs = state.bot_state.write();
                        if *bs == BotState::Purchasing {
                            *bs = BotState::Idle;
                            true
                        } else {
                            false
                        }
                    };
                    if should_close {
                        warn!(
                            "[AH] Slot 31 stayed empty after 1500ms — closing empty view {}",
                            window_id
                        );
                        *state.purchase_start_time.write() = None;
                        *state.pending_purchase_at_ms.write() = None;
                        clear_pending_purchases(state);
                        send_raw_close(bot, window_id, &state.handlers);
                    }
                }
            } else if window_title.contains("Confirm Purchase") {
                // Log time from /viewauction to Confirm Purchase window.
                // This is the buy-click → server-processes → OpenScreen RTT.
                if let Some(t0) = *state.purchase_start_time.read() {
                    info!(
                        "[Timing] /viewauction → Confirm Purchase opened: {:.1}ms",
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
                // CRITICAL: exactly ONE confirm click per purchase. Every confirm
                // click that reaches Hypixel runs an escrow transaction, and a
                // second click on an auction we already bought runs another one
                // that fails with AUCTION_EXPIRED_OR_NOT_FOUND and refunds. The old
                // handler re-clicked every 50 ms while the window was still open,
                // but Hypixel takes 45-114 ms to close it after a buy, so the retry
                // almost always fired after the purchase had gone through: 180 of
                // 195 confirm windows on juvenilemilky286 got 2+ confirm clicks and
                // each buy ran 1.3-2.1 escrow transactions. Repeated escrow hits on
                // one auction by one player are server-side economy data that no
                // vanilla client produces. So: one click, then wait for the server
                // to close the window.
                let skip_was_sent = state.skip_click_sent.swap(false, Ordering::Relaxed);
                let bed_skip_pair_sent_at = BED_SKIP_PAIR.lock().take();
                if !skip_was_sent {
                    send_raw_click(bot, window_id, 11);
                }

                let opened_at = tokio::time::Instant::now();
                let preclick_miss_at = confirm_miss_at(
                    opened_at,
                    bed_skip_pair_sent_at.map(bed_skip_pair_confirm_due),
                );
                // Keep the 250 ms of poll time after the miss deadline, so a pair
                // that pushed it out can still be topped up by the one click.
                let settle_deadline = (opened_at
                    + tokio::time::Duration::from_millis(CONFIRM_PURCHASE_SETTLE_MS))
                .max(
                    preclick_miss_at + tokio::time::Duration::from_millis(CONFIRM_PRECLICK_MISS_MS),
                );
                let mut reactive_click_sent = !skip_was_sent;
                while state.handlers.current_window_id() == Some(window_id)
                    && tokio::time::Instant::now() < settle_deadline
                {
                    if reactive_confirm_due(
                        reactive_click_sent,
                        state.escrow_seen.load(Ordering::Relaxed),
                        tokio::time::Instant::now() >= preclick_miss_at,
                    ) {
                        // The pre-click never landed: no escrow message and the
                        // server would have closed the window by now. Send the one
                        // reactive click.
                        warn!(
                            "[AH] Skip pre-click did not land within {}ms — sending the one confirm click",
                            CONFIRM_PRECLICK_MISS_MS
                        );
                        send_raw_click(bot, window_id, 11);
                        reactive_click_sent = true;
                        // A bed skip pair's Confirm lands one trip after it was
                        // sent, and that wait is in `preclick_miss_at`: needing
                        // this click means the pair's Buy was refused before the
                        // lift, so the pair reached Hypixel before it.
                        if bed_skip_pair_sent_at.is_some() {
                            trip_bed_skip(
                                state,
                                "the pair's Confirm never landed, so the pair came before the bed lifted",
                            );
                        }
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(CONFIRM_POLL_MS)).await;
                }

                // No-op when the server already closed it (send_raw_close checks).
                send_raw_close(bot, window_id, &state.handlers);
                *state.bot_state.write() = BotState::Idle;
            }
        }
        BotState::Bazaar => {
            // Full bazaar order-placement flow matching TypeScript placeBazaarOrder().
            // Context (item_name, amount, price_per_unit, is_buy_order) was stored in
            // execute_command when the BazaarBuyOrder / BazaarSellOrder command ran.
            //
            // Steps:
            //  1. Search-results page  ("Bazaar" in title, step == Initial)
            //     → find the item by name, click it.
            //  2. Item-detail page  (has "Create Buy Order" / "Create Sell Offer" slot)
            //     → click the right button.
            //  3. Amount screen  (has "Custom Amount" slot, buy orders only)
            //     → click Custom Amount, then write sign.
            //  4. Price screen   (has "Custom Price" slot)
            //     → click Custom Price, then write sign.
            //  5. Confirm screen  (step == SetPrice, no other matching slot)
            //     → click slot 13.
            //
            // Sign writing is handled separately in the OpenSignEditor packet handler below.

            let item_name = state.bazaar_item_name.read().clone();
            let is_buy_order = *state.bazaar_is_buy_order.read();
            let current_step = *state.bazaar_step.read();

            info!(
                "[Bazaar] Window: \"{}\" | step: {:?}",
                window_title, current_step
            );

            // Poll every 20ms for up to 1500ms for slots to be populated by ContainerSetContent.
            // Polling the (in-memory) menu is far more reliable than a fixed sleep because
            // ContainerSetContent may arrive at any time after OpenScreen — and it breaks the
            // instant the slot appears, so it never waits longer than detection needs.
            let poll_deadline =
                tokio::time::Instant::now() + tokio::time::Duration::from_millis(1500);

            // Helper: read the current slots from the menu
            let read_slots = || {
                let menu = bot.menu().expect("client inventory unavailable");
                menu.slots()
            };

            // Determine which button name to look for on the item-detail page
            let order_btn_name = if is_buy_order {
                "Create Buy Order"
            } else {
                "Create Sell Offer"
            };

            // Step 2: Item-detail page — poll for the order-creation button.
            // Only relevant when we haven't clicked an order button yet (Initial or SearchResults).
            // Skipped for SelectOrderType and beyond because order buttons only appear on the
            // item-detail page, not on price/amount/confirm screens.
            if current_step == BazaarStep::Initial || current_step == BazaarStep::SearchResults {
                // Poll until we find either "Create Buy Order" or "Create Sell Offer"
                let order_button_slot = loop {
                    // Guard: if a newer window has opened this handler is stale — bail out.
                    if *state.last_window_id.read() != window_id {
                        debug!(
                            "[Bazaar] Window {} superseded during order-button poll, aborting",
                            window_id
                        );
                        return;
                    }
                    let slots = read_slots();
                    let buy_s = find_slot_by_name(&slots, "Create Buy Order");
                    let sell_s = find_slot_by_name(&slots, "Create Sell Offer");
                    let found = if is_buy_order { buy_s } else { sell_s };
                    if found.is_some() {
                        break found;
                    }
                    // Also break early if we're on a search-results or amount/price screen
                    // (those don't have order buttons, no point waiting)
                    let has_custom_amount = find_slot_by_name(&slots, "Custom Amount").is_some();
                    let has_custom_price = find_slot_by_name(&slots, "Custom Price").is_some();
                    if has_custom_amount || has_custom_price {
                        break None;
                    }
                    // Any window with "Bazaar" in the title is a search-results / category page —
                    // those never contain order buttons, so break immediately.
                    if window_title.contains("Bazaar") {
                        break None;
                    }
                    if tokio::time::Instant::now() >= poll_deadline {
                        // Log all non-empty slots for debugging
                        warn!(
                            "[Bazaar] Polling timed out waiting for \"{}\" in \"{}\"",
                            order_btn_name, window_title
                        );
                        for (i, item) in slots.iter().enumerate() {
                            if let Some(name) = get_item_display_name_from_slot(item) {
                                warn!("[Bazaar]   slot {}: {}", i, name);
                            }
                        }
                        break None;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
                };

                if let Some(i) = order_button_slot {
                    // Final guard before clicking — reject if a newer window has taken over.
                    if *state.last_window_id.read() != window_id {
                        debug!(
                            "[Bazaar] Window {} superseded before order-button click, aborting",
                            window_id
                        );
                        return;
                    }
                    info!(
                        "[Bazaar] Item detail: clicking \"{}\" at slot {}",
                        order_btn_name, i
                    );
                    *state.bazaar_step.write() = BazaarStep::SelectOrderType;
                    // Click the instant the button is detected — no fixed delay.
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                    return;
                }
            }

            // Step 1: Search-results page — "Bazaar" in title, step == Initial.
            // Handles both "Bazaar" (plain search) and "Bazaar ➜ "ItemName"" (filtered results)
            // where the item appears in the grid but order buttons are not yet visible.
            if window_title.contains("Bazaar") && current_step == BazaarStep::Initial {
                info!("[Bazaar] Search results: looking for \"{}\"", item_name);
                *state.bazaar_step.write() = BazaarStep::SearchResults;

                // Poll briefly for the item to appear in search results
                let found = loop {
                    if *state.last_window_id.read() != window_id {
                        return;
                    }
                    let slots = read_slots();
                    let f = find_slot_by_name(&slots, &item_name);
                    if f.is_some() || tokio::time::Instant::now() >= poll_deadline {
                        break f;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
                };

                match found {
                    Some(i) => {
                        if *state.last_window_id.read() != window_id {
                            return;
                        }
                        info!("[Bazaar] Found item at slot {}", i);
                        // Click the instant the item is detected — no fixed delay.
                        click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                    }
                    None => {
                        warn!(
                            "[Bazaar] Item \"{}\" not found in search results; going idle",
                            item_name
                        );
                        send_raw_close(bot, window_id, &state.handlers);
                        *state.bot_state.write() = BotState::Idle;
                    }
                }
                return;
            }

            // ── Step 5: Confirm screen (step == SetPrice) ────────────────────
            // Past the amount/price steps the only thing left is pressing the
            // confirm button (slot 13). Handle it here, ahead of the amount/price
            // poll below, so we don't wait on that poll before confirming. Detect
            // slot 13 by polling tightly and click the instant it's populated —
            // no fixed delay. If it never populates, abort rather than click an
            // empty slot.
            if current_step == BazaarStep::SetPrice {
                *state.bazaar_step.write() = BazaarStep::Confirm;
                // Clear rejection flag before clicking so we only capture the
                // response to *this* placement attempt.
                state.bazaar_order_rejected.store(false, Ordering::Relaxed);

                const CONFIRM_SLOT: usize = 13;
                // Poll every 20ms (≤800ms cap) for slot 13 to hold a real item,
                // since ContainerSetContent may lag OpenScreen. Breaks the instant
                // it's ready — no polling slower than detection needs.
                let confirm_deadline =
                    tokio::time::Instant::now() + tokio::time::Duration::from_millis(800);
                let confirm_ready = loop {
                    if *state.last_window_id.read() != window_id {
                        return;
                    }
                    let slots = read_slots();
                    if slots
                        .get(CONFIRM_SLOT)
                        .map(|s| !s.is_empty())
                        .unwrap_or(false)
                    {
                        break true;
                    }
                    if tokio::time::Instant::now() >= confirm_deadline {
                        break false;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
                };
                if !confirm_ready {
                    warn!("[Bazaar] Confirm button (slot {}) never populated — aborting instead of clicking an empty slot", CONFIRM_SLOT);
                    send_raw_close(bot, window_id, &state.handlers);
                    *state.bot_state.write() = BotState::Idle;
                    return;
                }

                info!("[Bazaar] Confirm screen: clicking slot {}", CONFIRM_SLOT);
                // Click the instant slot 13 is detected — no fixed delay.
                click_window_slot(bot, &state.last_window_id, window_id, CONFIRM_SLOT as i16).await;

                // NOT a padding delay: this is the rejection window. The
                // limit/"price not competitive" reply arrives async as a chat
                // message that flips the flags below, so give it a brief moment
                // before deciding whether the order really placed (otherwise we'd
                // log/emit a placed order that the server actually rejected). Runs
                // after the click, so it never delays the buy itself.
                tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;

                if state.bazaar_at_limit.load(Ordering::Relaxed) {
                    warn!("[Bazaar] Order rejected (at limit) — not emitting BazaarOrderPlaced");
                } else if state.bazaar_order_rejected.load(Ordering::Relaxed) {
                    warn!("[Bazaar] Order rejected (price not competitive) — not emitting BazaarOrderPlaced");
                } else {
                    let item = item_name.clone();
                    let amount = *state.bazaar_amount.read();
                    let price_per_unit = *state.bazaar_price_per_unit.read();
                    let total_value = amount as f64 * price_per_unit;
                    log_bazaar_order_placed(is_buy_order, &item, total_value);
                    let _ = state.event_tx.send(BotEvent::BazaarOrderPlaced {
                        item_name: item,
                        amount,
                        price_per_unit,
                        is_buy_order,
                        purse: state.get_purse(),
                    });
                    info!("[Bazaar] ===== ORDER COMPLETE =====");
                }
                send_raw_close(bot, window_id, &state.handlers);
                *state.bot_state.write() = BotState::Idle;
                return;
            }

            // ── Steps 3-4: Amount / Price screens ────────────────────────────
            // The confirm screen was already handled and returned above, so poll
            // here for whichever "Custom Amount" / "Custom Price" slot this screen
            // exposes. Poll every 20ms (≤1500ms cap) — ContainerSetContent may lag
            // OpenScreen — and break the instant the slot appears so we never wait
            // longer than detection actually needs.
            let poll_deadline2 =
                tokio::time::Instant::now() + tokio::time::Duration::from_millis(1500);
            let (amount_slot, price_slot) = loop {
                if *state.last_window_id.read() != window_id {
                    return;
                }
                let slots = read_slots();
                let ca = if is_buy_order {
                    find_slot_by_name(&slots, "Custom Amount")
                } else {
                    None
                };
                let cp = find_slot_by_name(&slots, "Custom Price");
                if ca.is_some() || cp.is_some() || tokio::time::Instant::now() >= poll_deadline2 {
                    break (ca, cp);
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
            };

            // Step 3: Amount screen (buy orders only)
            if let (Some(i), true) = (
                amount_slot,
                is_buy_order && current_step == BazaarStep::SelectOrderType,
            ) {
                if *state.last_window_id.read() != window_id {
                    return;
                }
                info!(
                    "[Bazaar] Amount screen: clicking Custom Amount at slot {}",
                    i
                );
                *state.bazaar_step.write() = BazaarStep::SetAmount;
                click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                // Sign response is sent in the OpenSignEditor packet handler
            }
            // Step 4: Price screen
            else if let (Some(i), true) = (
                price_slot,
                current_step == BazaarStep::SelectOrderType
                    || current_step == BazaarStep::SetAmount,
            ) {
                if *state.last_window_id.read() != window_id {
                    return;
                }
                info!("[Bazaar] Price screen: clicking Custom Price at slot {}", i);
                *state.bazaar_step.write() = BazaarStep::SetPrice;
                click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                // Sign response is sent in the OpenSignEditor packet handler
            }
            // Any other window/step combination has no actionable slot here — fall
            // through and do nothing rather than click a slot that isn't there.
        }
        BotState::InstaSelling => {
            // Sell a dominant inventory item via /bz → Sell Instantly to free space.
            // Triggered by ManageOrders when inventory is full and one item type occupies
            // more than half the player inventory slots.
            //
            // Flow (reuses bazaar_step for sub-state):
            //   Initial       — bazaar search page: find item by name, click it
            //   SearchResults — item detail page: find "Sell Instantly", click it
            //   SelectOrderType — confirmation/warning page: wait ≤5 s, confirm
            //
            // After confirmation the bot opens /bz and returns to ManagingOrders so the
            // collect loop can retry now that there is inventory space.
            let item_name = match state.insta_sell_item.read().clone() {
                Some(name) => name,
                None => {
                    warn!("[InstaSell] No item name stored, closing window and going idle");
                    send_raw_close(bot, window_id, &state.handlers);
                    *state.bot_state.write() = BotState::Idle;
                    return;
                }
            };

            // Abort if this window has already been superseded
            if *state.last_window_id.read() != window_id {
                return;
            }

            let step = *state.bazaar_step.read();
            info!(
                "[InstaSell] Window: \"{}\" | step: {:?} | item: \"{}\"",
                window_title, step, item_name
            );

            tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
            if *state.last_window_id.read() != window_id {
                return;
            }

            if step == BazaarStep::Initial && window_title.contains("Bazaar") {
                // Search results: find the item by name and click it
                let poll_deadline =
                    tokio::time::Instant::now() + tokio::time::Duration::from_millis(1500);
                let item_slot = loop {
                    if *state.last_window_id.read() != window_id {
                        return;
                    }
                    let slots = bot.menu().expect("client inventory unavailable").slots();
                    if let Some(i) = find_slot_by_name(&slots, &item_name) {
                        break Some(i);
                    }
                    if tokio::time::Instant::now() >= poll_deadline {
                        break None;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                };
                match item_slot {
                    Some(i) => {
                        if *state.last_window_id.read() != window_id {
                            return;
                        }
                        info!(
                            "[InstaSell] Found \"{}\" at slot {}, clicking",
                            item_name, i
                        );
                        *state.bazaar_step.write() = BazaarStep::SearchResults;
                        click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                    }
                    None => {
                        warn!("[InstaSell] Item \"{}\" not found in bazaar search, closing window and going idle", item_name);
                        send_raw_close(bot, window_id, &state.handlers);
                        *state.insta_sell_item.write() = None;
                        *state.bot_state.write() = BotState::Idle;
                    }
                }
            } else if step == BazaarStep::SearchResults {
                // Item detail page: find "Sell Instantly" and click it
                let poll_deadline =
                    tokio::time::Instant::now() + tokio::time::Duration::from_millis(1500);
                let sell_slot = loop {
                    if *state.last_window_id.read() != window_id {
                        return;
                    }
                    let slots = bot.menu().expect("client inventory unavailable").slots();
                    if let Some(i) = find_slot_by_name(&slots, "Sell Instantly") {
                        break Some(i);
                    }
                    if tokio::time::Instant::now() >= poll_deadline {
                        break None;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                };
                match sell_slot {
                    Some(i) => {
                        if *state.last_window_id.read() != window_id {
                            return;
                        }
                        info!("[InstaSell] Clicking \"Sell Instantly\" at slot {}", i);
                        *state.bazaar_step.write() = BazaarStep::SelectOrderType;
                        click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                    }
                    None => {
                        warn!("[InstaSell] \"Sell Instantly\" not found, closing window and going idle");
                        send_raw_close(bot, window_id, &state.handlers);
                        *state.insta_sell_item.write() = None;
                        *state.bot_state.write() = BotState::Idle;
                    }
                }
            } else if step == BazaarStep::SelectOrderType {
                // Confirmation page (warning may be present for up to 5 seconds).
                // Wait up to 5 s for a "Confirm" button, then click it.
                info!("[InstaSell] Waiting up to 5s for confirm button...");
                let confirm_deadline =
                    tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
                let confirm_slot = loop {
                    if *state.last_window_id.read() != window_id {
                        return;
                    }
                    let slots = bot.menu().expect("client inventory unavailable").slots();
                    if let Some(i) = find_slot_by_name(&slots, "Confirm") {
                        break Some(i);
                    }
                    if tokio::time::Instant::now() >= confirm_deadline {
                        break None;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                };
                if *state.last_window_id.read() != window_id {
                    return;
                }
                match confirm_slot {
                    Some(i) => {
                        info!("[InstaSell] Clicking Confirm at slot {}", i);
                        click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                    }
                    None => {
                        // Confirm button did not appear within 5 s — the sell may have already
                        // completed silently (no warning shown) or failed.  Log and continue so
                        // ManageOrders can retry; avoid clicking a random slot.
                        warn!("[InstaSell] Confirm button not found after 5s — sell may have completed or failed");
                    }
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                // Reset and return to ManagingOrders so collect can retry
                info!("[InstaSell] Complete — returning to ManageOrders");
                *state.insta_sell_item.write() = None;
                *state.bazaar_step.write() = BazaarStep::Initial;
                state.inventory_full.store(false, Ordering::Relaxed);
                *state.bot_state.write() = BotState::ManagingOrders;
                send_chat_command(bot, "/bz");
            }
        }
        BotState::ClaimingPurchased => {
            if window_title.contains("Auction House") {
                // Hardcoded slot 13 for "Your Bids" navigation — matches TypeScript clickWindow(bot, 13)
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                info!("[ClaimPurchased] Auction House opened - clicking slot 13 (Your Bids)");
                click_window_slot(bot, &state.last_window_id, window_id, 13).await;
            } else if window_title.contains("Your Bids") {
                info!("[ClaimPurchased] Your Bids opened - looking for Claim All or Sold item");
                // Wait for ContainerSetContent to arrive and populate slots
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                let mut found = false;
                // First look for Claim All by name (most reliable, matches TypeScript pattern)
                if let Some(i) = find_slot_by_name(&slots, "Claim All") {
                    info!("[ClaimPurchased] Found Claim All at slot {}", i);
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                    send_raw_close(bot, window_id, &state.handlers);
                    *state.bot_state.write() = BotState::Idle;
                    found = true;
                }
                if !found {
                    // Look for a claimable purchased item using the same
                    // indicators as ClaimingSold (sold!, ended, expired,
                    // click to claim, claim your) — not just "Status: Sold".
                    // Only scan window slots, not player inventory.
                    let window_slot_count = window_content_slot_count(slots.len());
                    for (i, item) in slots.iter().enumerate().take(window_slot_count) {
                        if is_claimable_auction_slot(item) {
                            info!("[ClaimPurchased] Found claimable item at slot {}", i);
                            click_window_slot(bot, &state.last_window_id, window_id, i as i16)
                                .await;
                            // Stay in ClaimingPurchased — next window should be BIN Auction View
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        info!("[ClaimPurchased] Nothing to claim, closing window and going idle");
                        send_raw_close(bot, window_id, &state.handlers);
                        *state.bot_state.write() = BotState::Idle;
                    }
                }
            } else if window_title.contains("BIN Auction View")
                || window_title.contains("Auction View")
            {
                info!("[ClaimPurchased] Auction View opened - clicking slot 31 to collect");
                tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                click_window_slot(bot, &state.last_window_id, window_id, 31).await;
                send_raw_close(bot, window_id, &state.handlers);
                *state.bot_state.write() = BotState::Idle;
            } else {
                // Unrecognized window while claiming purchased — close and go idle.
                warn!(
                    "[ClaimPurchased] Unexpected window '{}' — closing and going idle",
                    window_title
                );
                send_raw_close(bot, window_id, &state.handlers);
                *state.bot_state.write() = BotState::Idle;
            }
        }
        BotState::ClaimingSold => {
            if window_title.contains("Auction House") {
                info!("[ClaimSold] Auction House opened - navigating to Manage Auctions (slot 15)");
                // Wait for ContainerSetContent to arrive and populate slots
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                // Prefer name-based match so a Hypixel UI shift is handled automatically;
                // fall back to the well-known slot 15 (same fixed slot the Selling flow uses).
                if let Some(i) = find_slot_by_name(&slots, "Manage Auctions")
                    .or_else(|| find_slot_by_name(&slots, "My Auctions"))
                {
                    info!("[ClaimSold] Clicking Manage/My Auctions at slot {}", i);
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                } else {
                    info!("[ClaimSold] Manage/My Auctions not found by name, clicking slot 15");
                    click_window_slot(bot, &state.last_window_id, window_id, 15).await;
                }
            } else if is_my_auctions_window_title(window_title) {
                info!("[ClaimSold] My/Manage Auctions opened - looking for claimable items");
                // Wait for ContainerSetContent to arrive and populate slots
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                // Only scan the window slots (typically 0..27 for a 3-row GUI),
                // not the player inventory at the bottom, to avoid false matches.
                let window_slot_count = window_content_slot_count(slots.len());
                // On a co-op profile this window also lists what co-op members
                // put up, and "Claim All" would sweep their coins into our
                // purse. With `only_claim_own_auctions` on we never press it and
                // fall through to the per-slot scan, which checks ownership.
                let own_only = crate::auction_ownership::enabled();
                let claim_all = if own_only {
                    None
                } else {
                    find_slot_by_name(&slots, "Claim All")
                };
                // Look for Claim All first
                if let Some(i) = claim_all {
                    info!("[ClaimSold] Clicking Claim All at slot {}", i);
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                    // Claim All finishes everything — close window and go idle
                    send_raw_close(bot, window_id, &state.handlers);
                    state.auction_slot_blocked.store(false, Ordering::Relaxed);
                    *state.bot_state.write() = BotState::Idle;
                } else {
                    // Look for first claimable item (only window slots)
                    let mut found = false;
                    let mut skipped_foreign = 0usize;
                    for (i, item) in slots.iter().enumerate().take(window_slot_count) {
                        if !is_claimable_auction_slot(item) {
                            continue;
                        }
                        if own_only && !claim_slot_is_ours(item, i) {
                            skipped_foreign += 1;
                            continue;
                        }
                        info!("[ClaimSold] Clicking claimable item at slot {}", i);
                        click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                        // Stay in ClaimingSold — Hypixel re-opens Manage Auctions after the detail
                        found = true;
                        break;
                    }
                    if !found {
                        if skipped_foreign > 0 {
                            info!(
                                "[ClaimSold] Nothing of ours to claim — left {} claimable auction(s) \
                                 alone, they were not listed by this account (only_claim_own_auctions \
                                 is on). Closing window and going idle",
                                skipped_foreign
                            );
                        } else {
                            info!("[ClaimSold] Nothing to claim, closing window and going idle");
                        }
                        send_raw_close(bot, window_id, &state.handlers);
                        state.auction_slot_blocked.store(false, Ordering::Relaxed);
                        *state.bot_state.write() = BotState::Idle;
                    }
                }
            } else if window_title.contains("BIN Auction View")
                || window_title.contains("Auction View")
            {
                info!("[ClaimSold] Auction detail opened - looking for Claim button");
                tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                // Prefer fixed slot 31 in auction detail; use name matching only as fallback.
                let slot_31_name = slots
                    .get(31)
                    .and_then(get_item_display_name_from_slot)
                    .unwrap_or_default();
                let slot_31_lower = remove_mc_colors(&slot_31_name).to_lowercase();
                // Guard ONLY against the relist/create button: when an auction was
                // already claimed, this view can offer "Sell Again"/"Create BIN
                // Auction" at slot 31 — clicking it would relist the item (the
                // earlier "Unexpected window 'Create BIN Auction'" bug). For every
                // other case default to clicking the claim slot, because the slot-31
                // name read sometimes races the window content (it arrives a tick
                // later) and an over-strict "only if it literally says claim" check
                // silently dropped legitimate single-item claims.
                let slot_31_is_relist = slot_31_lower.contains("create")
                    || slot_31_lower.contains("sell again")
                    || slot_31_lower.contains("relist")
                    || slot_31_lower.contains("bin auction")
                    || slot_31_lower.contains("auction again");
                if slot_31_is_relist {
                    warn!("[ClaimSold] Slot 31 is a relist/create button — closing (avoiding accidental relist)");
                    send_raw_close(bot, window_id, &state.handlers);
                    state.auction_slot_blocked.store(false, Ordering::Relaxed);
                    *state.bot_state.write() = BotState::Idle;
                } else if slot_31_lower.contains("claim") || slot_31_lower.contains("collect") {
                    info!("[ClaimSold] Clicking preferred Claim slot 31");
                    click_window_slot(bot, &state.last_window_id, window_id, 31).await;
                } else if let Some(i) = find_slot_by_name(&slots, "Claim")
                    .or_else(|| find_slot_by_name(&slots, "Collect"))
                {
                    info!(
                        "[ClaimSold] Falling back to Claim/Collect name match at slot {}",
                        i
                    );
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                } else {
                    // Ambiguous (likely the slot-31 item hasn't synced yet) and NOT a
                    // relist button — click slot 31, the historical claim position.
                    info!("[ClaimSold] Claim name not yet resolved — clicking slot 31 (claim position)");
                    click_window_slot(bot, &state.last_window_id, window_id, 31).await;
                }
                // Spawn a short watchdog: if Hypixel doesn't re-open Manage Auctions within
                // 1.5 s, transition to Idle so the command queue can proceed.
                let claim_state_ref = state.bot_state.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_millis(1500)).await;
                    if *claim_state_ref.read() == BotState::ClaimingSold {
                        info!("[ClaimSold] No follow-up window after 1.5s, going idle");
                        *claim_state_ref.write() = BotState::Idle;
                    }
                });
            } else {
                // Unrecognized window while claiming — close and go idle to avoid
                // getting stuck in an unexpected GUI.
                warn!(
                    "[ClaimSold] Unexpected window '{}' — closing and going idle",
                    window_title
                );
                send_raw_close(bot, window_id, &state.handlers);
                state.auction_slot_blocked.store(false, Ordering::Relaxed);
                *state.bot_state.write() = BotState::Idle;
            }
        }
        BotState::CancellingAuction => {
            // Cancel auction flow: /ah → Manage Auctions → find auction → Cancel Auction → Confirm
            if window_title.contains("Auction House") {
                info!("[CancelAuction] Auction House opened - navigating to Manage Auctions");
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                if let Some(i) = find_slot_by_name(&slots, "Manage Auctions")
                    .or_else(|| find_slot_by_name(&slots, "My Auctions"))
                {
                    info!("[CancelAuction] Clicking Manage/My Auctions at slot {}", i);
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                } else {
                    info!("[CancelAuction] Manage/My Auctions not found by name, clicking slot 15");
                    click_window_slot(bot, &state.last_window_id, window_id, 15).await;
                }
            } else if is_my_auctions_window_title(window_title) {
                info!("[CancelAuction] Manage Auctions opened - searching for target auction");
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                let target_name = state.cancel_auction_item_name.read().clone();
                let target_bid = *state.cancel_auction_starting_bid.read();
                let target_lower = target_name.to_lowercase();
                // Find the auction slot matching item_name + starting_bid
                let mut found = false;
                for (i, item) in slots.iter().enumerate() {
                    if item.is_empty() {
                        continue;
                    }
                    let display_name = match get_item_display_name_from_slot(item) {
                        Some(n) => n,
                        None => continue,
                    };
                    let clean = remove_mc_colors(&display_name).to_lowercase();
                    if !clean.contains(&target_lower) {
                        continue;
                    }
                    // Verify price matches for accurate identification
                    let lore = get_item_lore_from_slot(item);
                    let price = extract_price_from_lore(&lore);
                    if let Some(p) = price {
                        if p != target_bid {
                            continue;
                        }
                    }
                    // Verify this is an active auction (not sold/expired)
                    let combined_lower = lore.join("\n").to_lowercase();
                    if combined_lower.contains("sold!")
                        || combined_lower.contains("expired")
                        || contains_word_ended(&combined_lower)
                    {
                        continue;
                    }
                    info!(
                        "[CancelAuction] Found matching auction '{}' at slot {} (price: {:?})",
                        display_name, i, price
                    );
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                    found = true;
                    break;
                }
                if !found {
                    info!("[CancelAuction] Target auction not found in Manage Auctions, closing window and going idle");
                    send_raw_close(bot, window_id, &state.handlers);
                    *state.cancel_auction_relist.write() = None;
                    *state.cancel_auction_inventory_baseline.write() = None;
                    *state.bot_state.write() = BotState::Idle;
                }
            } else if window_title.contains("BIN Auction View")
                || window_title.contains("Auction View")
            {
                info!("[CancelAuction] Auction detail opened - looking for Cancel Auction button");
                tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                if let Some(i) = find_slot_by_name(&slots, "Cancel Auction") {
                    info!("[CancelAuction] Clicking Cancel Auction at slot {}", i);
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                } else {
                    info!("[CancelAuction] Cancel Auction button not found, closing window and going idle");
                    send_raw_close(bot, window_id, &state.handlers);
                    *state.cancel_auction_relist.write() = None;
                    *state.cancel_auction_inventory_baseline.write() = None;
                    *state.bot_state.write() = BotState::Idle;
                }
                // Watchdog: go idle if no follow-up window in 2s. Do NOT
                // discard the pending relist yet: Hypixel confirms cancellation
                // via chat and that line can arrive after this 2s mark.
                let cancel_state_ref = state.bot_state.clone();
                let cancel_relist_ref = state.cancel_auction_relist.clone();
                let cancel_baseline_ref = state.cancel_auction_inventory_baseline.clone();
                let pending_spec = state.cancel_auction_relist.read().clone();
                tokio::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_millis(2000)).await;
                    if *cancel_state_ref.read() == BotState::CancellingAuction {
                        info!("[CancelAuction] No follow-up window after 2s, going idle");
                        *cancel_state_ref.write() = BotState::Idle;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(13000)).await;
                    if pending_spec.is_some() {
                        let mut pending = cancel_relist_ref.write();
                        if *pending == pending_spec
                            && *cancel_state_ref.read() != BotState::CancellingAuction
                        {
                            *pending = None;
                            *cancel_baseline_ref.write() = None;
                        }
                    }
                });
            } else if window_title.contains("Confirm") {
                info!("[CancelAuction] Confirm window opened - confirming cancellation");
                tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                // Click Confirm button — typically slot 11 or find by name
                if let Some(i) = find_slot_by_name(&slots, "Confirm") {
                    info!("[CancelAuction] Clicking Confirm at slot {}", i);
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                } else {
                    info!("[CancelAuction] Confirm not found by name, clicking slot 11");
                    click_window_slot(bot, &state.last_window_id, window_id, 11).await;
                }
                info!(
                    "[CancelAuction] Auction cancellation confirmed, closing window and going idle"
                );
                send_raw_close(bot, window_id, &state.handlers);
                let cancelled_name = state.cancel_auction_item_name.read().clone();
                let cancelled_bid = *state.cancel_auction_starting_bid.read();
                // Kept for the day Hypixel does show a confirm window. In
                // practice it does not, and the chat handler is what fires;
                // whichever wins, the de-dupe stops a double webhook.
                emit_auction_cancelled(
                    state,
                    cancelled_name,
                    cancelled_bid.max(0) as u64,
                    None,
                    "confirm window",
                );
                *state.bot_state.write() = BotState::Idle;
            }
        }
        BotState::Selling => {
            let sale = state.command_generation.load(Ordering::SeqCst);
            // Full auction creation flow matching TypeScript sellHandler.ts
            // Exact slot numbers from TypeScript: slot 15 (AH nav), slot 48 (BIN type),
            // slot 31 (price setter), slot 33 (duration), slot 29 (confirm), slot 11 (final confirm)

            // Wait for ContainerSetContent to populate slots
            tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;

            let step = *state.auction_step.read();
            let item_name = state.auction_item_name.read().clone();
            let item_slot_opt = *state.auction_item_slot.read();
            let menu = bot.menu().expect("client inventory unavailable");
            let slots = menu.slots();

            info!("[Auction] Window: \"{}\" | step: {:?}", window_title, step);

            // If the sell was aborted (e.g. stuck item in auction slot), do not
            // proceed — close the window and bail.  The retry task spawned by the
            // chat handler will re-open /ah once the window is closed.
            if state.auction_sell_aborted.load(Ordering::Relaxed) {
                warn!(
                    "[Auction] Window opened but auction sell aborted — closing window {}",
                    window_id
                );
                send_raw_close(bot, window_id, &state.handlers);
                return;
            }

            match step {
                AuctionStep::Initial => {
                    // "Auction House" opened — click slot 15 (nav to Manage Auctions)
                    if window_title.contains("Auction House") {
                        info!("[Auction] AH opened, clicking slot 15 (Manage Auctions nav)");
                        *state.auction_step.write() = AuctionStep::OpenManage;
                        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 15).await;
                    }
                }
                AuctionStep::OpenManage => {
                    // "Manage Auctions" opened — find "Create Auction" button by name
                    if window_title.contains("Manage Auctions") {
                        if let Some(i) = find_slot_by_name(&slots, "Create Auction") {
                            // Check if the profile is really at its auction slot cap.
                            // Hypixel shows the real cap (including co-op bonus slots)
                            // in this button's lore; parse counts instead of matching
                            // the bare word "limit".
                            let lore = get_item_lore_from_slot(&slots[i]);
                            if auction_lore_at_limit(&lore) {
                                warn!("[Auction] Maximum auction count reached, going idle");
                                state.auction_at_limit.store(true, Ordering::Relaxed);
                                send_raw_close(bot, window_id, &state.handlers);
                                *state.bot_state.write() = BotState::Idle;
                                return;
                            }
                            info!("[Auction] Clicking Create Auction at slot {}", i);
                            *state.auction_step.write() = AuctionStep::ClickCreate;
                            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                            click_window_slot(bot, &state.last_window_id, window_id, i as i16)
                                .await;
                        } else {
                            warn!(
                                "[Auction] Create Auction not found in Manage Auctions, going idle"
                            );
                            send_raw_close(bot, window_id, &state.handlers);
                            *state.bot_state.write() = BotState::Idle;
                        }
                    } else if window_title.contains("Create Auction")
                        && !window_title.contains("BIN")
                    {
                        // Co-op AH or similar: jumped directly to "Create Auction" — click slot 48 (BIN)
                        info!("[Auction] Skipped Manage Auctions, in Create Auction — clicking slot 48 (BIN)");
                        *state.auction_step.write() = AuctionStep::SelectBIN;
                        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 48).await;
                    } else if window_title.contains("Create BIN Auction") {
                        // Co-op AH opened "Create BIN Auction" directly (skipping Manage Auctions).
                        // Run the SelectBIN logic inline.
                        info!("[Auction] Co-op AH: jumped straight to Create BIN Auction, handling as SelectBIN");
                        clear_auction_preview_slot(bot, state, window_id, &slots).await;
                        let player_start = *menu.player_slots_range().start();
                        let target_slot = if let Some(mj_slot) = item_slot_opt {
                            if (9..=44).contains(&mj_slot) {
                                let offset = (mj_slot as usize) - 9;
                                let ws = player_start + offset;
                                if ws < slots.len() && !slots[ws].is_empty() {
                                    Some(ws)
                                } else {
                                    find_slot_by_name(&slots, &item_name)
                                }
                            } else {
                                find_slot_by_name(&slots, &item_name)
                            }
                        } else {
                            find_slot_by_name(&slots, &item_name)
                        };
                        // Safety: only ever click a real, non-empty PLAYER-inventory slot.
                        // A name-search fallback can otherwise resolve to a GUI/control slot
                        // or an emptied slot; clicking that to "sell" a non-item is an
                        // impossible action Hypixel Watchdog flags. Invalid → fall through to
                        // the abort branch below instead of clicking garbage.
                        let target_slot = target_slot.filter(|&i| {
                            i >= player_start && i < slots.len() && !slots[i].is_empty()
                        });
                        if let Some(i) = target_slot {
                            if stack_price_mismatch(
                                slots[i].count(),
                                *state.auction_priced_count.read(),
                            ) {
                                refuse_stacked_listing(
                                    bot,
                                    state,
                                    window_id,
                                    &item_name,
                                    slots[i].count().max(0) as u32,
                                );
                                return;
                            }
                            info!("[Auction] Co-op AH: clicking item at slot {}", i);
                            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                            click_window_slot(bot, &state.last_window_id, window_id, i as i16)
                                .await;
                            tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                            info!("[Auction] Co-op AH: clicking slot 31 (price setter)");
                            *state.auction_step.write() = AuctionStep::PriceSign;
                            click_window_slot(bot, &state.last_window_id, window_id, 31).await;
                        } else {
                            warn!(
                                "[Auction] Co-op AH: item \"{}\" not found, going idle",
                                item_name
                            );
                            send_raw_close(bot, window_id, &state.handlers);
                            *state.bot_state.write() = BotState::Idle;
                        }
                    }
                }
                AuctionStep::ClickCreate => {
                    // "Create Auction" opened — click slot 48 (BIN auction type)
                    if window_title.contains("Create Auction") && !window_title.contains("BIN") {
                        info!("[Auction] Create Auction window opened, clicking slot 48 (BIN)");
                        *state.auction_step.write() = AuctionStep::SelectBIN;
                        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 48).await;
                    } else if window_title.contains("Create BIN Auction") {
                        // Hypixel sometimes opens "Create BIN Auction" directly after clicking
                        // "Create Auction" in Manage Auctions (skipping the type-select step).
                        // Run SelectBIN logic inline so the flow continues without getting stuck.
                        info!("[Auction] ClickCreate: jumped straight to Create BIN Auction, handling as SelectBIN");
                        // Clear a stuck item in the auction preview slot (same guard as SelectBIN).
                        clear_auction_preview_slot(bot, state, window_id, &slots).await;
                        let player_start = *menu.player_slots_range().start();
                        let target_slot = if let Some(mj_slot) = item_slot_opt {
                            if (9..=44).contains(&mj_slot) {
                                let offset = (mj_slot as usize) - 9;
                                let ws = player_start + offset;
                                if ws < slots.len() && !slots[ws].is_empty() {
                                    Some(ws)
                                } else {
                                    find_slot_by_name(&slots, &item_name)
                                }
                            } else {
                                find_slot_by_name(&slots, &item_name)
                            }
                        } else {
                            find_slot_by_name(&slots, &item_name)
                        };
                        // Safety: only ever click a real, non-empty PLAYER-inventory slot —
                        // never a GUI/display slot or an empty slot (selling a non-item is an
                        // impossible action Watchdog flags). But if the resolved slot is
                        // rejected (e.g. a whole-window name search matched a GUI display
                        // slot), fall back to searching ONLY the player inventory so a
                        // legitimately-held item is still listed instead of aborting the sale.
                        let target_slot = target_slot
                            .filter(|&i| {
                                i >= player_start && i < slots.len() && !slots[i].is_empty()
                            })
                            .or_else(|| {
                                find_inventory_slot_by_name(&slots, player_start, &item_name)
                            });
                        if let Some(i) = target_slot {
                            if stack_price_mismatch(
                                slots[i].count(),
                                *state.auction_priced_count.read(),
                            ) {
                                refuse_stacked_listing(
                                    bot,
                                    state,
                                    window_id,
                                    &item_name,
                                    slots[i].count().max(0) as u32,
                                );
                                return;
                            }
                            info!(
                                "[Auction] ClickCreate→SelectBIN: clicking item at slot {}",
                                i
                            );
                            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                            click_window_slot(bot, &state.last_window_id, window_id, i as i16)
                                .await;
                            tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                            info!(
                                "[Auction] ClickCreate→SelectBIN: clicking slot 31 (price setter)"
                            );
                            *state.auction_step.write() = AuctionStep::PriceSign;
                            click_window_slot(bot, &state.last_window_id, window_id, 31).await;
                        } else {
                            warn!("[Auction] ClickCreate→SelectBIN: item \"{}\" not found, going idle", item_name);
                            send_raw_close(bot, window_id, &state.handlers);
                            *state.bot_state.write() = BotState::Idle;
                        }
                    }
                }
                AuctionStep::SelectBIN => {
                    // "Create BIN Auction" opened first time (setPrice=false in TS)
                    // Find item by slot or by name, click it, then click slot 31 for price sign
                    if window_title.contains("Create BIN Auction") {
                        // Proactive fix: if the auction item preview slot (slot 13) already
                        // has an item (e.g. from a previously failed auction creation or a
                        // purchased item auto-placed by the server), click it first to clear
                        // the slot so our item can be placed without triggering "You already
                        // have an item in the auction slot!".
                        clear_auction_preview_slot(bot, state, window_id, &slots).await;

                        // Calculate inventory slot: mineflayer_slot - 9 + window_player_start
                        let player_start = *menu.player_slots_range().start();
                        let target_slot = if let Some(mj_slot) = item_slot_opt {
                            // TypeScript: itemSlot = data.slot - bot.inventory.inventoryStart + sellWindow.inventoryStart
                            // mineflayer inventoryStart = 9; slots 9-44 are player inventory (36 slots)
                            if (9..=44).contains(&mj_slot) {
                                let offset = (mj_slot as usize) - 9;
                                let ws = player_start + offset;
                                if ws < slots.len() && !slots[ws].is_empty() {
                                    info!(
                                        "[Auction] Using computed slot {} for item (mj_slot={})",
                                        ws, mj_slot
                                    );
                                    Some(ws)
                                } else {
                                    info!("[Auction] Computed slot {} empty/invalid, falling back to name search", ws);
                                    find_slot_by_name(&slots, &item_name)
                                }
                            } else {
                                info!("[Auction] mj_slot {} out of expected range 9-44, falling back to name search", mj_slot);
                                find_slot_by_name(&slots, &item_name)
                            }
                        } else {
                            find_slot_by_name(&slots, &item_name)
                        };

                        // Safety: only ever click a real, non-empty PLAYER-inventory slot —
                        // never a GUI/display slot or an empty slot (selling a non-item is an
                        // impossible action Watchdog flags). But if the resolved slot is
                        // rejected (e.g. a whole-window name search matched a GUI display
                        // slot), fall back to searching ONLY the player inventory so a
                        // legitimately-held item is still listed instead of aborting the sale.
                        let target_slot = target_slot
                            .filter(|&i| {
                                i >= player_start && i < slots.len() && !slots[i].is_empty()
                            })
                            .or_else(|| {
                                find_inventory_slot_by_name(&slots, player_start, &item_name)
                            });
                        if let Some(i) = target_slot {
                            if stack_price_mismatch(
                                slots[i].count(),
                                *state.auction_priced_count.read(),
                            ) {
                                refuse_stacked_listing(
                                    bot,
                                    state,
                                    window_id,
                                    &item_name,
                                    slots[i].count().max(0) as u32,
                                );
                                return;
                            }
                            info!("[Auction] Clicking item at slot {}", i);
                            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                            click_window_slot(bot, &state.last_window_id, window_id, i as i16)
                                .await;
                            // Click slot 31 (price setter) — sign will open, handled in OpenSignEditor
                            tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                            info!("[Auction] Clicking slot 31 (price setter)");
                            *state.auction_step.write() = AuctionStep::PriceSign;
                            click_window_slot(bot, &state.last_window_id, window_id, 31).await;
                        } else {
                            warn!("[Auction] Item \"{}\" not found in Create BIN Auction window, going idle", item_name);
                            send_raw_close(bot, window_id, &state.handlers);
                            *state.bot_state.write() = BotState::Idle;
                        }
                    }
                }
                AuctionStep::SetDuration => {
                    // "Create BIN Auction" opened second time (setPrice=true, durationSet=false in TS)
                    // Click slot 33 to open "Auction Duration" window
                    if window_title.contains("Create BIN Auction") {
                        info!("[Auction] Price set, clicking slot 33 (duration)");
                        *state.auction_step.write() = AuctionStep::DurationSign;
                        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 33).await;
                    }
                }
                AuctionStep::DurationSign => {
                    // "Auction Duration" window opened — click slot 16 to open sign for duration
                    if window_title.contains("Auction Duration") {
                        info!("[Auction] Auction Duration window opened, clicking slot 16 (sign trigger)");
                        // Sign handler (OpenSignEditor) will fire and advance step to ConfirmSell
                        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 16).await;
                    }
                }
                AuctionStep::ConfirmSell => {
                    // "Create BIN Auction" opened third time (setPrice=true, durationSet=true in TS)
                    // Click slot 29 to proceed to "Confirm BIN Auction"
                    if window_title.contains("Create BIN Auction") {
                        // Check if the sell was aborted (e.g. wrong item in auction slot)
                        if state.auction_sell_aborted.load(Ordering::Relaxed) {
                            warn!("[Auction] ConfirmSell aborted — wrong item detected, closing window");
                            send_raw_close(bot, window_id, &state.handlers);
                            // Stay in Selling state so the retry task can re-open /ah
                            return;
                        }
                        info!("[Auction] Both price and duration set, clicking slot 29 (confirm item)");
                        *state.auction_step.write() = AuctionStep::FinalConfirm;
                        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 29).await;
                    }
                }
                AuctionStep::FinalConfirm => {
                    // "Confirm BIN Auction" window — click slot 11 to finalize.
                    // AuctionListed event is emitted from the chat handler when Hypixel sends
                    // "BIN Auction started for ..." (matches TypeScript sellHandler.ts).
                    if window_title.contains("Confirm BIN Auction")
                        || window_title.contains("Confirm")
                    {
                        // Check if the sell was aborted (e.g. wrong item in auction slot)
                        if state.auction_sell_aborted.load(Ordering::Relaxed) {
                            warn!("[Auction] FinalConfirm aborted — wrong item detected, closing window");
                            send_raw_close(bot, window_id, &state.handlers);
                            // Stay in Selling state so the retry task can re-open /ah
                            return;
                        }
                        info!("[Auction] Confirm BIN Auction window, clicking slot 11 (final confirm)");
                        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 11).await;
                        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                        if state.command_generation.load(Ordering::SeqCst) != sale
                            || *state.bot_state.read() != BotState::Selling
                            || *state.auction_step.read() != AuctionStep::FinalConfirm
                            || state.auction_sell_aborted.load(Ordering::Relaxed)
                        {
                            return;
                        }
                        if let Some(id) =
                            listing_close_target(&state.handlers, window_id, open_menu_id(bot))
                        {
                            info!("[Auction] Closing listing window {}", id);
                            send_raw_close(bot, id, &state.handlers);
                        }
                        let mut current = state.bot_state.write();
                        if *current == BotState::Selling
                            && state.command_generation.load(Ordering::SeqCst) == sale
                        {
                            *current = BotState::Idle;
                        }
                    }
                }
                // PriceSign step: no window interaction needed; sign handler does the work
                AuctionStep::PriceSign => {}
            }
        }
        BotState::ManagingOrders => {
            // Bazaar order management. In startup mode (cancel_open=true) all existing orders
            // are cancelled after collecting filled ones. In collect-only mode (cancel_open=false,
            // used when triggered by BazaarOrderFilled or periodic checks) only filled orders
            // are collected and open orders are left untouched.
            // Flow: Bazaar window → find & click "Manage Orders" → iterate orders → handle each.

            // Check the internal deadline at every window event.  If exceeded, close
            // this window and return to Idle so the command queue isn't blocked.
            if check_manage_orders_deadline(bot, state, window_id) {
                return;
            }

            let cancel_open = state.manage_orders_cancel_open.load(Ordering::Relaxed);
            let target_item = state.manage_orders_target_item.read().clone();
            if window_title.contains("Bazaar") && !is_bazaar_orders_window_title(window_title) {
                // Bazaar page (main or category) — find "Manage Orders" button
                // dynamically.  Hypixel may rearrange slots across updates, so we
                // search by name instead of relying on a hardcoded slot index.
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                if *state.last_window_id.read() != window_id {
                    return;
                }
                let slots = bot.menu().expect("client inventory unavailable").slots();
                let manage_slot = find_slot_by_name(&slots, "Manage Orders")
                    .unwrap_or(MANAGE_ORDERS_FALLBACK_SLOT);
                info!(
                    "[ManageOrders] Bazaar window open, clicking Manage Orders (slot {})",
                    manage_slot
                );
                click_window_slot(bot, &state.last_window_id, window_id, manage_slot as i16).await;
            } else if is_bazaar_orders_window_title(window_title) {
                // ── Process ONE order per ManageOrders cycle ──
                // On Hypixel, clicking a filled order slot directly collects items/coins.
                // If the order is open (nothing to collect), "Order options" opens instead.
                // We process only one order then go Idle so bazaar flips aren't blocked.
                let mode_str = if cancel_open {
                    "cancel+collect"
                } else {
                    "collect-only"
                };
                info!(
                    "[ManageOrders] Processing orders ({}) — single order per cycle",
                    mode_str
                );
                let persistent_processed = &state.manage_orders_processed;

                // Wait for ContainerSetContent to populate the window
                tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
                if check_manage_orders_deadline(bot, state, window_id) {
                    return;
                }
                if *state.last_window_id.read() != window_id {
                    return;
                }

                let slots = bot.menu().expect("client inventory unavailable").slots();

                // ── Scan all order slots and pick the highest-priority one ──
                // Priority (collect-only mode): claimable/filled orders first,
                //   SELL before BUY within each tier.
                // Priority (cancel mode): SELL first, then BUY (all orders).
                //
                // Tuple: (slot, name, identity, order_key, claimable, filled_amount, order_amount, unit_price)
                type OrderEntry = (
                    usize,
                    String,
                    Option<(bool, String)>,
                    String,
                    bool,
                    Option<u64>,
                    u64,
                    f64,
                );
                let mut sell_orders: Vec<OrderEntry> = Vec::new();
                let mut buy_orders: Vec<OrderEntry> = Vec::new();

                for (i, item) in slots.iter().enumerate() {
                    if let Some(name) = get_item_display_name_from_slot(item) {
                        let lore = get_item_lore_from_slot(item);
                        let name_key = normalize_bazaar_order_text(&name);
                        if persistent_processed.read().contains(&name_key) {
                            continue;
                        }
                        let identity = parse_bazaar_order_identity(&name, &lore);
                        if !should_treat_as_bazaar_order_slot(&name, identity.as_ref()) {
                            continue;
                        }
                        let is_buy = identity
                            .as_ref()
                            .map(|(b, _)| *b)
                            .unwrap_or_else(|| is_buy_bazaar_order_name(&name));
                        let claimable = is_order_claimable_from_lore(&lore);
                        let filled_amount = parse_filled_amount_from_lore(&lore).map(|(f, _)| f);
                        let order_amount = parse_order_amount_from_lore(&lore).unwrap_or(0);
                        let unit_price = parse_unit_price_from_lore(&lore).unwrap_or(0.0);
                        let order_key = format!("{}::{}", i, name_key);
                        if is_buy {
                            buy_orders.push((
                                i,
                                name,
                                identity,
                                order_key,
                                claimable,
                                filled_amount,
                                order_amount,
                                unit_price,
                            ));
                        } else {
                            sell_orders.push((
                                i,
                                name,
                                identity,
                                order_key,
                                claimable,
                                filled_amount,
                                order_amount,
                                unit_price,
                            ));
                        }
                    }
                }

                let total_orders = sell_orders.len() + buy_orders.len();

                // Emit a reconciliation snapshot so the tracker can remove
                // stale entries that no longer exist in-game.
                {
                    let mut ingame_orders = Vec::with_capacity(total_orders);
                    for (_, name, identity, _, _, _, order_amount, unit_price) in
                        sell_orders.iter().chain(buy_orders.iter())
                    {
                        let is_buy = identity
                            .as_ref()
                            .map(|(b, _)| *b)
                            .unwrap_or_else(|| is_buy_bazaar_order_name(name));
                        let clean = clean_order_item_name(name, identity);
                        ingame_orders.push((clean, is_buy, *order_amount, *unit_price));
                    }
                    let _ = state
                        .event_tx
                        .send(BotEvent::BazaarOrdersSnapshot { ingame_orders });
                }

                // In collect-only mode, ONLY click claimable orders.  Open
                // (unfilled) orders have nothing to collect and clicking them
                // opens "Order options" which wastes a cycle and can leave the
                // bot stuck for the entire periodic-check interval.
                // However, stale orders that exceed the cancel-due-to-age threshold
                // must still be selected so they can be cancelled.
                let cancel_mins = state.bazaar_order_cancel_minutes_per_million;
                let mut inv_full = state.inventory_full.load(Ordering::Relaxed);
                // When the flag is set, double-check the actual inventory.
                // The flag can become stale after a manual instasell or
                // delayed Hypixel reminder ("stashed away").  If there are
                // enough free slots to hold a stack, clear the flag and let
                // BUY orders through.
                if inv_full {
                    let empty = count_empty_player_slots(bot);
                    if empty >= MIN_FREE_SLOTS_FOR_BUY as usize {
                        info!("[ManageOrders] inventory_full flag was set but {} empty slots found — clearing flag", empty);
                        state.inventory_full.store(false, Ordering::Relaxed);
                        inv_full = false;
                    }
                }
                let chosen_order: Option<OrderEntry> = if let Some(ref target) = target_item {
                    // Targeted cancel: find the specific order matching the web GUI
                    // request or COFL's `cancelOrder` message.
                    let tgt_norm =
                        crate::bazaar_tracker::normalize_for_match_pub(&target.item_name);
                    // All same-item, same-side orders are candidates. When COFL
                    // supplied a price, several orders may share the item+side at
                    // different price levels — the price picks the exact one.
                    let candidates: Vec<&OrderEntry> = sell_orders
                        .iter()
                        .chain(buy_orders.iter())
                        .filter(|(_, name, identity, _, _, _, _, _)| {
                            let order_is_buy = identity
                                .as_ref()
                                .map(|(b, _)| *b)
                                .unwrap_or_else(|| is_buy_bazaar_order_name(name));
                            if order_is_buy != target.is_buy {
                                return false;
                            }
                            let clean = clean_order_item_name(name, identity);
                            crate::bazaar_tracker::normalize_for_match_pub(&clean) == tgt_norm
                        })
                        .collect();
                    match target.price_per_unit {
                        // Price given: pick the candidate whose unit price is closest.
                        Some(tgt_price) => candidates
                            .into_iter()
                            .min_by(|a, b| {
                                let da = (a.7 - tgt_price).abs();
                                let db = (b.7 - tgt_price).abs();
                                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                            })
                            .cloned(),
                        // No price: first same-item, same-side order (legacy behaviour).
                        None => candidates.into_iter().next().cloned(),
                    }
                } else if !cancel_open {
                    // Always try claimable sell orders first (yield coins, no
                    // inventory space needed).
                    sell_orders
                        .iter()
                        .find(|&(_, _, _, _, claimable, _, _, _)| *claimable)
                        .cloned()
                        // Claimable buy orders — skip entirely when inventory is
                        // full so we don't waste a ManageOrders cycle opening /bz,
                        // navigating to the order, and then aborting.
                        .or_else(|| {
                            if inv_full {
                                None
                            } else {
                                buy_orders
                                    .iter()
                                    .find(|&(_, _, _, _, claimable, _, _, _)| *claimable)
                                    .cloned()
                            }
                        })
                        .or_else(|| {
                            sell_orders
                                .iter()
                                .find(|&(_, _, identity, _, claimable, _, _, _)| {
                                    !claimable
                                        && should_cancel_open_order_due_to_age(
                                            identity.clone(),
                                            cancel_mins,
                                        )
                                })
                                .cloned()
                        })
                        .or_else(|| {
                            buy_orders
                                .iter()
                                .find(|&(_, _, identity, _, claimable, _, _, _)| {
                                    !claimable
                                        && should_cancel_open_order_due_to_age(
                                            identity.clone(),
                                            cancel_mins,
                                        )
                                })
                                .cloned()
                        })
                } else {
                    // cancel mode: sell first, then buy (original behaviour)
                    sell_orders
                        .into_iter()
                        .next()
                        .or_else(|| buy_orders.into_iter().next())
                };

                match chosen_order {
                    None => {
                        // No orders to process — done.
                        info!("[ManageOrders] No actionable orders, closing window");
                        send_raw_close(bot, window_id, &state.handlers);
                        *state.manage_orders_deadline.write() = None;
                        state.bazaar_at_limit.store(false, Ordering::Relaxed);
                        *state.bot_state.write() = BotState::Idle;
                    }
                    Some((
                        i,
                        order_name,
                        order_identity,
                        _processed_key,
                        _claimable,
                        order_filled_amount,
                        _,
                        _,
                    )) => {
                        let order_is_buy = order_identity
                            .as_ref()
                            .map(|(b, _)| *b)
                            .unwrap_or_else(|| is_buy_bazaar_order_name(&order_name));

                        // Skip BUY orders when inventory is full (no room for items).
                        // Exception: cancel_open mode still clicks to cancel.
                        // Re-check actual inventory to catch space freed by manual
                        // instasell or other actions since the flag was set.
                        if order_is_buy && !cancel_open {
                            let still_full = state.inventory_full.load(Ordering::Relaxed);
                            if still_full {
                                let empty = count_empty_player_slots(bot);
                                if empty >= MIN_FREE_SLOTS_FOR_BUY as usize {
                                    info!("[ManageOrders] inventory_full flag stale — {} empty slots, proceeding with BUY order \"{}\"", empty, order_name);
                                    state.inventory_full.store(false, Ordering::Relaxed);
                                } else {
                                    warn!("[ManageOrders] Inventory full ({} empty slots) — skipping BUY order \"{}\"", empty, order_name);
                                    log_pending_claim(&order_name);
                                    persistent_processed
                                        .write()
                                        .insert(normalize_bazaar_order_text(&order_name));
                                    send_raw_close(bot, window_id, &state.handlers);
                                    *state.manage_orders_deadline.write() = None;
                                    *state.bot_state.write() = BotState::Idle;
                                    return;
                                }
                            }
                        }

                        // Store context for the Order options handler (Branch C)
                        *state.managing_order_context.write() = Some((
                            order_is_buy,
                            order_name.clone(),
                            order_identity.clone(),
                            order_filled_amount,
                        ));

                        info!(
                            "[ManageOrders] Clicking order at slot {}: \"{}\"",
                            i, order_name
                        );
                        click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;

                        // Wait up to 5 seconds for Hypixel's response.
                        // • If "Order options" opens → order is open, Branch C handles it.
                        // • If the window doesn't change → the order was collected directly
                        //   by clicking the slot (Hypixel collects filled orders on click).
                        // • If a new "Bazaar Orders" window opens (same list, new ID) →
                        //   the order was collected and Hypixel refreshed the list.
                        let click_deadline =
                            tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
                        let mut order_options_opened = false;
                        loop {
                            tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
                            if *state.last_window_id.read() != window_id {
                                // A new window opened — check its title to distinguish
                                // "Order options" (order is open) from a refreshed
                                // "Bazaar Orders" list (order was collected on click).
                                if let Some(new_title) = state.handlers.current_window_title() {
                                    if new_title.to_lowercase().contains("order options") {
                                        order_options_opened = true;
                                    }
                                    // else: Hypixel re-opened the orders list after
                                    // collecting — treat as successful direct collection.
                                } else {
                                    // No title available — assume Order options for safety.
                                    order_options_opened = true;
                                }
                                break;
                            }
                            if state.inventory_full.load(Ordering::Relaxed) && order_is_buy {
                                // Inventory is full — BUY items can't be claimed.
                                // Treat as if Order options opened so we do NOT falsely
                                // emit a BazaarOrderCollected event.
                                order_options_opened = true;
                                break;
                            }
                            if tokio::time::Instant::now() >= click_deadline {
                                break;
                            }
                        }

                        if !order_options_opened {
                            // No "Order options" window → order was collected by clicking.
                            // Emit the collected event.
                            info!(
                                "[ManageOrders] Order \"{}\" collected (no Order options opened)",
                                order_name
                            );
                            let _ = state.event_tx.send(BotEvent::BazaarOrderCollected {
                                item_name: clean_order_item_name(&order_name, &order_identity),
                                is_buy_order: order_is_buy,
                                // Direct collection = fully filled. Use parsed filled
                                // amount from lore; falls back to tracker amount in handler.
                                claimed_amount: order_filled_amount,
                                purse: state.get_purse(),
                            });
                            persistent_processed
                                .write()
                                .insert(normalize_bazaar_order_text(&order_name));
                            state.bazaar_at_limit.store(false, Ordering::Relaxed);
                        }
                        // else: "Order options" opened — Branch C handler takes over.
                        // It will handle collect/cancel/skip and then go Idle.

                        // Close this window and go Idle (one order per cycle).
                        if *state.last_window_id.read() == window_id {
                            send_raw_close(bot, window_id, &state.handlers);
                        }
                        if !order_options_opened {
                            // Only transition to Idle when the order was collected
                            // directly (no Order options window).  When Order options
                            // opened, the Order options handler (Branch C) takes over
                            // and is responsible for closing, clearing the deadline,
                            // and transitioning to Idle.  Setting Idle here races with
                            // the Branch C handler and can cause it to miss the
                            // ManagingOrders state, leaving the window stuck open.
                            *state.manage_orders_deadline.write() = None;
                            *state.bot_state.write() = BotState::Idle;
                        }

                        // If there are more orders to process, immediately
                        // re-queue ManageOrders so we don't wait for the
                        // periodic timer (up to 60s) between each order.
                        // Only re-queue when the order was collected directly
                        // (order_options_opened == false).  When Order options
                        // opened, the Order options handler takes over and will
                        // go Idle after it finishes — we must not re-queue here
                        // because that handler is still active.
                        if total_orders > 1 && !order_options_opened {
                            if let Some(queue) = state.command_queue.read().as_ref() {
                                if !queue.has_manage_orders() && target_item.is_none() {
                                    info!("[ManageOrders] {} more order(s) remain — re-queuing ManageOrders", total_orders - 1);
                                    queue.enqueue(
                                        crate::types::CommandType::ManageOrders {
                                            cancel_open,
                                            target_item: None,
                                        },
                                        crate::types::CommandPriority::Normal,
                                        false,
                                    );
                                }
                            }
                        }
                    }
                }
            } else if window_title.to_lowercase().contains("order options") {
                // Hypixel opened "Order options" after clicking an order in the list.
                // This means the order is OPEN (not filled — filled orders collect on click).
                // After handling ONE order, close and go Idle (one order per cycle).

                let order_ctx = state.managing_order_context.read().clone();
                let (order_name, order_identity, order_filled_amount) = match &order_ctx {
                    Some((_is_buy, name, identity, filled)) => {
                        (name.clone(), identity.clone(), *filled)
                    }
                    None => (String::new(), None, None),
                };
                let order_identity_for_clean =
                    order_ctx.as_ref().and_then(|(_, _, id, _)| id.clone());

                let name_key = normalize_bazaar_order_text(&order_name);
                if !name_key.is_empty() && state.manage_orders_processed.read().contains(&name_key)
                {
                    debug!(
                        "[ManageOrders] Order \"{}\" already processed — closing",
                        order_name
                    );
                    send_raw_close(bot, window_id, &state.handlers);
                    *state.manage_orders_deadline.write() = None;
                    *state.bot_state.write() = BotState::Idle;
                } else {
                    // Protect recently-placed orders (< 5 min) from cancellation,
                    // even in cancel_open (startup) mode.
                    let too_young_to_cancel = is_order_below_min_cancel_age(&order_identity);
                    if too_young_to_cancel {
                        info!(
                        "[ManageOrders] Order \"{}\" is less than {} seconds old — too young to cancel",
                        order_name, MIN_ORDER_AGE_BEFORE_CANCEL_SECS
                    );
                    }

                    // Determine cancel_due_to_age BEFORE deciding whether to skip.
                    // This allows stale orders to be cancelled even in collect-only mode.
                    let cancel_due_to_age = !cancel_open
                        && should_cancel_open_order_due_to_age(
                            order_identity,
                            state.bazaar_order_cancel_minutes_per_million,
                        );

                    // Check cancel retry limit early — if exceeded, close immediately.
                    let cancel_fail_key = normalize_bazaar_order_text(&order_name);
                    let prior_failures = *state
                        .order_cancel_failures
                        .read()
                        .get(&cancel_fail_key)
                        .unwrap_or(&0);
                    let cancel_exceeded = prior_failures >= MAX_CANCEL_RETRIES;

                    if cancel_exceeded && (cancel_open || cancel_due_to_age) && !too_young_to_cancel
                    {
                        warn!(
                        "[ManageOrders] Order \"{}\" exceeded {} cancel attempts — closing GUI and giving up",
                        order_name, MAX_CANCEL_RETRIES
                    );
                        if !name_key.is_empty() {
                            state.manage_orders_processed.write().insert(name_key);
                        }
                        if *state.last_window_id.read() == window_id {
                            send_raw_close(bot, window_id, &state.handlers);
                        }
                        *state.manage_orders_deadline.write() = None;
                        state.bazaar_at_limit.store(false, Ordering::Relaxed);
                        *state.bot_state.write() = BotState::Idle;
                    } else if (!cancel_open && !cancel_due_to_age) || too_young_to_cancel {
                        // Collect-only mode (or order too young to cancel).
                        // "Order options" opened, so this order is not 100% filled (those
                        // collect on click).  It may be PARTIALLY filled (has a Collect
                        // button) or completely open (no Collect button).
                        // Look for a Collect button first — if found, collect the partial
                        // fill before closing.
                        let probe_deadline =
                            tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
                        let mut collect_slot_probe: Option<usize> = None;
                        loop {
                            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                            if *state.last_window_id.read() != window_id {
                                break;
                            }
                            let slots_probe =
                                bot.menu().expect("client inventory unavailable").slots();
                            collect_slot_probe = find_slot_by_name(&slots_probe, "Collect")
                                .or_else(|| find_slot_by_name(&slots_probe, "Claim"))
                                .or_else(|| {
                                    find_slot_by_lore_contains(&slots_probe, "click to collect")
                                })
                                .or_else(|| find_slot_by_lore_contains(&slots_probe, "claim your"));
                            if collect_slot_probe.is_some() {
                                break;
                            }
                            // Also check for Cancel — if present but no Collect, order is
                            // truly open with nothing to collect.
                            let has_cancel = find_slot_by_name(&slots_probe, "Cancel").is_some()
                                || find_slot_by_lore_contains(&slots_probe, "click to cancel")
                                    .is_some();
                            if has_cancel {
                                break;
                            }
                            if tokio::time::Instant::now() >= probe_deadline {
                                break;
                            }
                        }

                        if let Some(cs) = collect_slot_probe {
                            // Partially filled order — collect before closing.
                            info!("[ManageOrders] Partially filled order \"{}\" — clicking Collect at slot {} (collect-only)", order_name, cs);
                            if *state.last_window_id.read() == window_id {
                                click_window_slot(bot, &state.last_window_id, window_id, cs as i16)
                                    .await;
                                if wait_for_collect_confirmation(
                                    bot,
                                    &state.last_window_id,
                                    window_id,
                                )
                                .await
                                {
                                    if let Some((ctx_is_buy, _, _, _)) = order_ctx.as_ref() {
                                        let _ =
                                            state.event_tx.send(BotEvent::BazaarOrderCollected {
                                                item_name: clean_order_item_name(
                                                    &order_name,
                                                    &order_identity_for_clean,
                                                ),
                                                is_buy_order: *ctx_is_buy,
                                                // Partial fill — use filled amount parsed from
                                                // the Manage Orders lore before we clicked.
                                                claimed_amount: order_filled_amount,
                                                purse: state.get_purse(),
                                            });
                                        // For BUY orders, cancel the remaining order after
                                        // collecting the partial fill.  This lets cofl send
                                        // sell recommendations for all collected items at
                                        // once instead of waiting for the full order to fill.
                                        // Skip if order is too young (< 5 min) — give it
                                        // more time to fill.
                                        if *ctx_is_buy && !too_young_to_cancel {
                                            let cancel_slot = find_slot_by_name(
                                                &bot.menu()
                                                    .expect("client inventory unavailable")
                                                    .slots(),
                                                "Cancel",
                                            )
                                            .or_else(|| {
                                                find_slot_by_lore_contains(
                                                    &bot.menu()
                                                        .expect("client inventory unavailable")
                                                        .slots(),
                                                    "click to cancel",
                                                )
                                            })
                                            .or_else(|| {
                                                find_slot_by_lore_contains(
                                                    &bot.menu()
                                                        .expect("client inventory unavailable")
                                                        .slots(),
                                                    "cancel order",
                                                )
                                            });
                                            if let Some(cs) = cancel_slot {
                                                if *state.last_window_id.read() == window_id {
                                                    info!("[ManageOrders] Cancelling remaining BUY order \"{}\" after partial collect — prefer immediate sell via cofl", order_name);
                                                    click_window_slot(
                                                        bot,
                                                        &state.last_window_id,
                                                        window_id,
                                                        cs as i16,
                                                    )
                                                    .await;
                                                    if wait_for_cancel_confirmation(
                                                        bot,
                                                        &state.last_window_id,
                                                        window_id,
                                                    )
                                                    .await
                                                    {
                                                        *state.manage_orders_cancelled.write() += 1;
                                                        state
                                                            .order_cancel_failures
                                                            .write()
                                                            .remove(&cancel_fail_key);
                                                        let _ = state.event_tx.send(
                                                            BotEvent::BazaarOrderCancelled {
                                                                item_name: clean_order_item_name(
                                                                    &order_name,
                                                                    &order_identity_for_clean,
                                                                ),
                                                                is_buy_order: true,
                                                                already_collected: true,
                                                                purse: state.get_purse(),
                                                            },
                                                        );
                                                    } else {
                                                        warn!("[ManageOrders] Cancel after partial BUY collect for \"{}\" was not confirmed", order_name);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    warn!("[ManageOrders] Collect click for partially filled \"{}\" was not confirmed", order_name);
                                }
                            }
                        } else {
                            debug!(
                                "[ManageOrders] Order \"{}\" is open — skipping ({})",
                                order_name,
                                if too_young_to_cancel {
                                    "too young to cancel"
                                } else {
                                    "collect-only mode"
                                }
                            );
                        }

                        if !name_key.is_empty() {
                            state.manage_orders_processed.write().insert(name_key);
                        }
                        if *state.last_window_id.read() == window_id {
                            send_raw_close(bot, window_id, &state.handlers);
                        }
                        *state.manage_orders_deadline.write() = None;
                        *state.bot_state.write() = BotState::Idle;

                        // Re-queue so remaining orders are processed without
                        // waiting for the full periodic-check interval.
                        if collect_slot_probe.is_some() {
                            if let Some(queue) = state.command_queue.read().as_ref() {
                                if !queue.has_manage_orders() {
                                    info!("[ManageOrders] Re-queuing ManageOrders after partial collect in Order options");
                                    queue.enqueue(
                                        crate::types::CommandType::ManageOrders {
                                            cancel_open,
                                            target_item: None,
                                        },
                                        crate::types::CommandPriority::Normal,
                                        false,
                                    );
                                }
                            }
                        }
                    } else {
                        // cancel_open mode OR cancel_due_to_age: look for Cancel/Collect buttons.
                        info!(
                    "[ManageOrders] Order options window opened ({}) — looking for Cancel/Collect buttons",
                    if cancel_open { "startup cancel mode" } else { "cancel due to age" }
                );

                        let action_deadline =
                            tokio::time::Instant::now() + tokio::time::Duration::from_secs(3);
                        let mut cancel_slot: Option<usize> = None;
                        let mut collect_slot: Option<usize> = None;
                        loop {
                            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                            if *state.last_window_id.read() != window_id {
                                break;
                            }
                            let slots2 = bot.menu().expect("client inventory unavailable").slots();
                            collect_slot = find_slot_by_name(&slots2, "Collect")
                                .or_else(|| find_slot_by_name(&slots2, "Claim"))
                                .or_else(|| find_slot_by_lore_contains(&slots2, "click to collect"))
                                .or_else(|| find_slot_by_lore_contains(&slots2, "claim your"));
                            cancel_slot = find_slot_by_name(&slots2, "Cancel")
                                .or_else(|| find_slot_by_lore_contains(&slots2, "click to cancel"))
                                .or_else(|| find_slot_by_lore_contains(&slots2, "cancel order"));
                            if collect_slot.is_some() || cancel_slot.is_some() {
                                break;
                            }
                            if tokio::time::Instant::now() >= action_deadline {
                                let slot_names: Vec<String> = slots2
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(idx, item)| {
                                        get_item_display_name_from_slot(item)
                                            .map(|n| format!("{}={}", idx, n))
                                    })
                                    .collect();
                                warn!(
                            "[ManageOrders] No Collect/Cancel button found in Order options — visible slots: [{}]",
                            slot_names.join(", ")
                        );
                                break;
                            }
                        }

                        if cancel_due_to_age && cancel_slot.is_some() {
                            info!(
                        "[ManageOrders] Open order \"{}\" exceeds cancel threshold ({}m/M) — will cancel (Order options)",
                        order_name, state.bazaar_order_cancel_minutes_per_million
                    );
                        }

                        if let Some(cs) = collect_slot {
                            if *state.last_window_id.read() == window_id {
                                info!(
                                    "[ManageOrders] Clicking Collect at slot {} in Order options",
                                    cs
                                );
                                click_window_slot(bot, &state.last_window_id, window_id, cs as i16)
                                    .await;
                                if wait_for_collect_confirmation(
                                    bot,
                                    &state.last_window_id,
                                    window_id,
                                )
                                .await
                                {
                                    if let Some((ctx_is_buy, _, _, _)) = order_ctx.as_ref() {
                                        let _ =
                                            state.event_tx.send(BotEvent::BazaarOrderCollected {
                                                item_name: clean_order_item_name(
                                                    &order_name,
                                                    &order_identity_for_clean,
                                                ),
                                                is_buy_order: *ctx_is_buy,
                                                // Partial or full fill from Order Options — use
                                                // filled amount parsed from the Manage Orders lore.
                                                claimed_amount: order_filled_amount,
                                                purse: state.get_purse(),
                                            });
                                    }
                                } else {
                                    warn!("[ManageOrders] Collect click for \"{}\" was not confirmed in Order options", order_name);
                                }
                                if (cancel_open || cancel_due_to_age) && !cancel_exceeded {
                                    if let Some(cancel_after) = find_slot_by_name(
                                        &bot.menu().expect("client inventory unavailable").slots(),
                                        "Cancel",
                                    ) {
                                        if *state.last_window_id.read() == window_id {
                                            info!("[ManageOrders] Clicking Cancel at slot {} after collecting in Order options", cancel_after);
                                            click_window_slot(
                                                bot,
                                                &state.last_window_id,
                                                window_id,
                                                cancel_after as i16,
                                            )
                                            .await;
                                            if wait_for_cancel_confirmation(
                                                bot,
                                                &state.last_window_id,
                                                window_id,
                                            )
                                            .await
                                            {
                                                *state.manage_orders_cancelled.write() += 1;
                                                state
                                                    .order_cancel_failures
                                                    .write()
                                                    .remove(&cancel_fail_key);
                                                if let Some((ctx_is_buy, _, _, _)) =
                                                    order_ctx.as_ref()
                                                {
                                                    let _ = state.event_tx.send(
                                                        BotEvent::BazaarOrderCancelled {
                                                            item_name: clean_order_item_name(
                                                                &order_name,
                                                                &order_identity_for_clean,
                                                            ),
                                                            is_buy_order: *ctx_is_buy,
                                                            already_collected: true,
                                                            purse: state.get_purse(),
                                                        },
                                                    );
                                                }
                                            } else {
                                                *state
                                                    .order_cancel_failures
                                                    .write()
                                                    .entry(cancel_fail_key.clone())
                                                    .or_insert(0) += 1;
                                                warn!("[ManageOrders] Cancel click for \"{}\" was not confirmed in Order options (attempt {})", order_name, prior_failures + 1);
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(cs) = cancel_slot {
                            if (cancel_open || cancel_due_to_age) && !cancel_exceeded {
                                if *state.last_window_id.read() == window_id {
                                    info!("[ManageOrders] Clicking Cancel at slot {} in Order options", cs);
                                    click_window_slot(
                                        bot,
                                        &state.last_window_id,
                                        window_id,
                                        cs as i16,
                                    )
                                    .await;
                                    if wait_for_cancel_confirmation(
                                        bot,
                                        &state.last_window_id,
                                        window_id,
                                    )
                                    .await
                                    {
                                        *state.manage_orders_cancelled.write() += 1;
                                        state
                                            .order_cancel_failures
                                            .write()
                                            .remove(&cancel_fail_key);
                                        if let Some((ctx_is_buy, _, _, _)) = order_ctx.as_ref() {
                                            let _ = state.event_tx.send(
                                                BotEvent::BazaarOrderCancelled {
                                                    item_name: clean_order_item_name(
                                                        &order_name,
                                                        &order_identity_for_clean,
                                                    ),
                                                    is_buy_order: *ctx_is_buy,
                                                    already_collected: false,
                                                    purse: state.get_purse(),
                                                },
                                            );
                                        }
                                    } else {
                                        *state
                                            .order_cancel_failures
                                            .write()
                                            .entry(cancel_fail_key.clone())
                                            .or_insert(0) += 1;
                                        warn!("[ManageOrders] Cancel click for \"{}\" was not confirmed in Order options (attempt {})", order_name, prior_failures + 1);
                                    }
                                }
                            } else if !cancel_open && !cancel_due_to_age {
                                debug!("[ManageOrders] Skipping open order \"{}\" in Order options (collect-only mode)", order_name);
                            }
                        } else {
                            warn!(
                                "[ManageOrders] No actionable button in Order options for \"{}\"",
                                order_name
                            );
                        }

                        // Mark as processed, close, and go Idle (one order per cycle)
                        if !name_key.is_empty() {
                            state.manage_orders_processed.write().insert(name_key);
                        }
                        if *state.last_window_id.read() == window_id {
                            send_raw_close(bot, window_id, &state.handlers);
                        }
                        *state.manage_orders_deadline.write() = None;
                        state.bazaar_at_limit.store(false, Ordering::Relaxed);
                        *state.bot_state.write() = BotState::Idle;

                        // Re-queue so remaining orders are processed promptly.
                        if let Some(queue) = state.command_queue.read().as_ref() {
                            if !queue.has_manage_orders() {
                                info!("[ManageOrders] Re-queuing ManageOrders after Order options (cancel/collect)");
                                queue.enqueue(
                                    crate::types::CommandType::ManageOrders {
                                        cancel_open,
                                        target_item: None,
                                    },
                                    crate::types::CommandPriority::Normal,
                                    false,
                                );
                            }
                        }
                    }
                }
            } else {
                // Unexpected window title while in ManagingOrders state.
                // Re-navigate to /bz to get back on track.
                warn!(
                    "[ManageOrders] Unexpected window \"{}\" — closing and re-opening /bz",
                    window_title
                );
                close_window_and_reopen_bz(bot, state, window_id).await;
            }
        }
        BotState::SellingInventoryBz => {
            // Sell whole inventory instantly via /bz → "Sell Inventory Now"
            // → "Selling whole inventory" (slot 11).
            //
            // Flow (reuses bazaar_step for sub-state):
            //   Initial          — bazaar main page: find & click "Sell Inventory Now"
            //   SearchResults    — confirmation page: click slot 11 to confirm
            //
            // If inventory has no instasellable items, Hypixel sends
            // "You don't have anything to sell!" in chat and does not open
            // the confirmation window.
            let step = *state.bazaar_step.read();
            if *state.last_window_id.read() != window_id {
                return;
            }

            if step == BazaarStep::Initial && window_title.contains("Bazaar") {
                // Bazaar page (main or category) — find "Sell Inventory Now"
                // button dynamically.
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                if *state.last_window_id.read() != window_id {
                    return;
                }
                let slots = bot.menu().expect("client inventory unavailable").slots();
                let sell_inv_slot = find_slot_by_name(&slots, "Sell Inventory Now")
                    .unwrap_or(SELL_INVENTORY_NOW_FALLBACK_SLOT);
                info!("[SellInventoryBz] Bazaar window open — clicking 'Sell Inventory Now' at slot {}", sell_inv_slot);
                *state.bazaar_step.write() = BazaarStep::SearchResults;
                click_window_slot(bot, &state.last_window_id, window_id, sell_inv_slot as i16)
                    .await;
            } else if step == BazaarStep::SearchResults {
                // Confirmation page — click slot 11 ("Selling whole inventory")
                info!("[SellInventoryBz] Confirmation window open — clicking slot 11 to sell");
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                if *state.last_window_id.read() != window_id {
                    return;
                }
                click_window_slot(bot, &state.last_window_id, window_id, 11).await;
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                info!("[SellInventoryBz] Done — closing window and going idle");
                send_raw_close(bot, window_id, &state.handlers);
                *state.bazaar_step.write() = BazaarStep::Initial;
                *state.bot_state.write() = BotState::Idle;
            }
        }
        BotState::CheckingCookie => {
            // Opened by /sbmenu — search every slot for a Booster Cookie buff indicator
            // (lore contains "Duration:"). Matches TypeScript cookieHandler.ts slot 51 check.
            info!("[Cookie] /sbmenu window opened — scanning for cookie buff...");
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
            let menu = bot.menu().expect("client inventory unavailable");
            let slots = menu.slots();
            let auto_cookie_hours = *state.auto_cookie_hours.read();

            let mut cookie_time_secs: Option<u64> = None;
            for item in slots.iter() {
                let lore = get_item_lore_from_slot(item);
                let lore_text = lore.join(" ");
                if lore_text.to_lowercase().contains("duration") {
                    let secs = parse_cookie_duration_secs(&lore_text);
                    cookie_time_secs = Some(secs);
                    break;
                }
            }

            // Close the SkyBlock menu before proceeding
            send_raw_close(bot, window_id, &state.handlers);
            tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;

            match cookie_time_secs {
                None => {
                    // No duration found — either no cookie is active or menu didn't load
                    info!("[Cookie] Cookie duration not found in /sbmenu — skipping buy");
                    *state.bot_state.write() = BotState::Idle;
                }
                Some(secs) => {
                    let hours = secs / 3600;
                    let color = if hours >= auto_cookie_hours {
                        "§a"
                    } else {
                        "§c"
                    };
                    let _ = state.event_tx.send(BotEvent::ChatMessage(format!(
                        "§f[§4BAF§f]: §3Cookie time remaining: {}{}h§3 (threshold: {}h)",
                        color, hours, auto_cookie_hours
                    )));
                    info!(
                        "[Cookie] Cookie time: {}h, threshold: {}h",
                        hours, auto_cookie_hours
                    );
                    *state.cookie_time_secs.write() = secs;

                    if hours >= auto_cookie_hours {
                        info!("[Cookie] Cookie time sufficient — skipping buy");
                        *state.bot_state.write() = BotState::Idle;
                    } else {
                        // Need to buy a cookie — use get_purse() via scoreboard
                        let purse = state.get_purse().unwrap_or(0);
                        // Require at least 7.5M coins (1.5× 5M default price) before buying
                        const MIN_PURSE_FOR_COOKIE: u64 = 7_500_000;
                        if purse < MIN_PURSE_FOR_COOKIE {
                            let _ = state.event_tx.send(BotEvent::ChatMessage(format!(
                                "§f[§4BAF§f]: §c[AutoCookie] Not enough coins to buy cookie (need 7.5M, have {}M)",
                                purse / 1_000_000
                            )));
                            warn!(
                                "[Cookie] Insufficient coins ({}) — skipping cookie buy",
                                purse
                            );
                            *state.bot_state.write() = BotState::Idle;
                        } else {
                            info!(
                                "[Cookie] Buying cookie ({}h remaining < {}h threshold)...",
                                hours, auto_cookie_hours
                            );
                            let _ = state.event_tx.send(BotEvent::ChatMessage(
                                "§f[§4BAF§f]: §6[AutoCookie] Buying booster cookie...".to_string(),
                            ));
                            *state.cookie_step.write() = CookieStep::Initial;
                            send_chat_command(bot, "/bz Booster Cookie");
                            *state.bot_state.write() = BotState::BuyingCookie;
                        }
                    }
                }
            }
        }
        BotState::BuyingCookie => {
            // Multi-step cookie buy flow matching TypeScript cookieHandler.ts buyCookie().
            let step = *state.cookie_step.read();
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

            if step == CookieStep::Initial && window_title.contains("Bazaar") {
                // Bazaar search results: click slot 11 (the cookie item)
                info!("[Cookie] Bazaar opened — clicking cookie item (slot 11)");
                click_window_slot(bot, &state.last_window_id, window_id, 11).await;
                *state.cookie_step.write() = CookieStep::ItemDetail;
            } else if step == CookieStep::ItemDetail {
                // Cookie item detail: click slot 10 (Buy Instantly)
                info!("[Cookie] Cookie detail — clicking Buy Instantly (slot 10)");
                click_window_slot(bot, &state.last_window_id, window_id, 10).await;
                *state.cookie_step.write() = CookieStep::BuyConfirm;
            } else if step == CookieStep::BuyConfirm {
                // Atomically advance to WaitingForCookie before any sleeps.
                // This prevents concurrent window events (e.g. the Bazaar re-opening the
                // item-detail page after purchase) from triggering additional buys.
                // Lock is acquired, checked, updated, then released before any I/O.
                let claimed = {
                    let mut step_write = state.cookie_step.write();
                    if *step_write == CookieStep::BuyConfirm {
                        *step_write = CookieStep::WaitingForCookie;
                        true
                    } else {
                        false
                    }
                };
                if !claimed {
                    // Another concurrent handler already processed this step — close
                    // any stale window and bail out.
                    info!("[Cookie] BuyConfirm already handled by another task — closing window");
                    send_raw_close(bot, window_id, &state.handlers);
                    return;
                }

                // Purchase confirmation: click slot 10 to confirm
                info!("[Cookie] Buy confirmation — clicking Confirm (slot 10)");
                click_window_slot(bot, &state.last_window_id, window_id, 10).await;
                // Let the purchase process; the Bazaar may re-open the item-detail window
                // after purchase — that is handled by the WaitingForCookie branch below.
                tokio::time::sleep(tokio::time::Duration::from_millis(2000)).await;
                // Close the purchase/item-detail window if still open
                send_raw_close(bot, window_id, &state.handlers);
                tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

                // Find cookie in inventory and consume it by right-clicking.
                // Matches TypeScript: bot.equip(item, 'hand') → bot.activateItem() → click slot 11.
                let menu = bot.menu().expect("client inventory unavailable");
                let all_slots = menu.slots();
                let player_range = menu.player_slots_range();
                let cookie_slot =
                    all_slots[player_range.clone()]
                        .iter()
                        .enumerate()
                        .find_map(|(i, item)| {
                            let name = get_item_display_name_from_slot(item)
                                .unwrap_or_default()
                                .to_lowercase();
                            if name.contains("booster cookie") || name.contains("cookie") {
                                Some(i)
                            } else {
                                None
                            }
                        });

                match cookie_slot {
                    Some(idx) => {
                        info!("[Cookie] Found cookie at player inventory index {} — equipping and consuming", idx);
                        // Player slots: 0-26 = main inventory, 27-35 = hotbar.
                        // A main-inventory cookie is moved to hotbar slot 0 first.
                        if let Err(e) = use_inventory_item(bot, state, idx).await {
                            warn!("[Cookie] Could not right-click the cookie: {e}");
                            let _ = state.event_tx.send(BotEvent::ChatMessage(format!(
                                "§f[§4BAF§f]: §c[AutoCookie] Could not use the cookie: {e}"
                            )));
                            *state.cookie_step.write() = CookieStep::Initial;
                            *state.bot_state.write() = BotState::Idle;
                            return;
                        }
                        info!("[Cookie] Right-clicked cookie — waiting for cookie GUI");

                        // Transition to ConsumingCookie so the next OpenScreen event
                        // (the cookie activation GUI) is handled correctly.
                        *state.cookie_step.write() = CookieStep::ConsumingCookie;
                    }
                    None => {
                        warn!("[Cookie] Cookie not found in inventory after purchase");
                        let _ = state.event_tx.send(BotEvent::ChatMessage(
                            "§f[§4BAF§f]: §c[AutoCookie] Cookie purchased but not found in inventory".to_string()
                        ));
                        *state.bot_state.write() = BotState::Idle;
                    }
                }
            } else if step == CookieStep::WaitingForCookie {
                // Between clicking Confirm and right-clicking the cookie in inventory.
                // Any window that opens here (e.g. Bazaar re-opening item detail) is
                // unexpected — close it immediately and do nothing else.
                info!("[Cookie] Unexpected window while waiting for cookie in inventory — closing");
                send_raw_close(bot, window_id, &state.handlers);
            } else if step == CookieStep::ConsumingCookie {
                // Atomically claim the consume step so only one concurrent handler fires.
                // Lock is acquired, checked, updated, then released before any I/O.
                let claimed = {
                    let mut step_write = state.cookie_step.write();
                    if *step_write == CookieStep::ConsumingCookie {
                        // Advance past ConsumingCookie to prevent re-entry.
                        *step_write = CookieStep::Initial;
                        true
                    } else {
                        false
                    }
                };
                if !claimed {
                    // Already handled — close stale window and bail.
                    info!(
                        "[Cookie] ConsumingCookie already handled by another task — closing window"
                    );
                    send_raw_close(bot, window_id, &state.handlers);
                    return;
                }

                // Cookie GUI opened — click slot 11 to consume the cookie
                info!("[Cookie] Cookie GUI opened — clicking slot 11 to consume");
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                click_window_slot(bot, &state.last_window_id, window_id, 11).await;
                tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

                // Close the cookie GUI
                send_raw_close(bot, window_id, &state.handlers);

                let current_time = *state.cookie_time_secs.read();
                let new_hours = (current_time + 4 * 86400) / 3600;
                let old_hours = current_time / 3600;
                let _ = state.event_tx.send(BotEvent::ChatMessage(format!(
                    "§f[§4BAF§f]: §aBought and consumed booster cookie! Time: {}h → {}h",
                    old_hours, new_hours
                )));
                info!(
                    "[Cookie] Cookie consumed successfully! Time: {}h → {}h",
                    old_hours, new_hours
                );
                *state.bot_state.write() = BotState::Idle;
            }
        }
        _ => {
            // Not in a state that requires window interaction
        }
    }
}

/// Parse a cookie duration string from lore text and return seconds.
/// Handles "Duration: Xd Xh Xm" format (matching TypeScript parseCookieDuration).
fn parse_cookie_duration_secs(lore_text: &str) -> u64 {
    let clean = remove_mc_colors(lore_text);
    let mut total: u64 = 0;
    if let Some(m) = regex_first_u64(&clean, r"(\d+)d") {
        total += m * 86400;
    }
    if let Some(m) = regex_first_u64(&clean, r"(\d+)h") {
        total += m * 3600;
    }
    if let Some(m) = regex_first_u64(&clean, r"(\d+)m") {
        total += m * 60;
    }
    total
}

/// Helper: extract first captured u64 from a simple regex pattern (no deps on regex crate).
fn regex_first_u64(text: &str, pattern: &str) -> Option<u64> {
    // Simple manual parser for patterns like r"(\d+)d"
    // We only need to handle "Nd", "Nh", "Nm" patterns.
    let suffix = pattern.trim_start_matches(r"(\d+)");
    let suffix = suffix.trim_end_matches(')');
    for word in text.split_whitespace() {
        if word.ends_with(suffix) {
            let num_part = word.trim_end_matches(suffix);
            if let Ok(n) = num_part.trim_matches(',').parse::<u64>() {
                return Some(n);
            }
        }
    }
    None
}

fn extract_item_nbt_components(item_data: &azalea_inventory::ItemStackData) -> serde_json::Value {
    match serde_json::to_value(&item_data.component_patch) {
        Ok(value) => {
            if value.as_object().is_some_and(|o| o.is_empty()) {
                serde_json::Value::Null
            } else {
                value
            }
        }
        Err(e) => {
            if should_suppress_component_patch_serialization_warning(&e) {
                // Full component_patch failed to serialize (e.g. HashMap<Enchantment, i32>
                // keys don't pass serde_json's strict map-key check). Fall back to
                // extracting individual components that serialize cleanly.
                // This preserves COFL-critical data: ExtraAttributes (custom_data),
                // display name (custom_name), lore, head texture (profile), and
                // tooltip visibility (tooltip_display).
                let obj = extract_serializable_components(item_data);
                if obj.is_empty() {
                    debug!(
                        "[Inventory] Skipping component patch NBT extraction due to expected serialization limitation"
                    );
                    serde_json::Value::Null
                } else {
                    debug!("[Inventory] Full component_patch failed; extracted {} individual components", obj.len());
                    serde_json::Value::Object(obj)
                }
            } else {
                warn!(
                    "[Inventory] Failed to serialize component patch for NBT extraction: {}",
                    e
                );
                serde_json::Value::Null
            }
        }
    }
}

/// Extract individual item components that are known to serialize without errors.
/// Used as a fallback when the full component_patch serialization fails (e.g., due to
/// HashMap<Enchantment, i32> non-string map keys in enchanted items).
fn extract_serializable_components(
    item_data: &azalea_inventory::ItemStackData,
) -> serde_json::Map<String, serde_json::Value> {
    use azalea_inventory::components::{CustomData, CustomName, Lore, Profile, TooltipDisplay};
    let mut obj = serde_json::Map::new();

    // minecraft:custom_data — Hypixel SkyBlock ExtraAttributes (item id, uuid, etc.)
    if let Some(custom_data) = item_data.component_patch.get::<CustomData>() {
        if let Ok(nbt_val) = serde_json::to_value(&custom_data.nbt) {
            if !nbt_val.is_null() {
                obj.insert("minecraft:custom_data".to_string(), nbt_val);
            }
        }
    }
    // minecraft:custom_name — human-readable display name (e.g. "Stellar Mithril Drill SX-R326")
    if let Some(cn) = item_data.component_patch.get::<CustomName>() {
        if let Ok(val) = serde_json::to_value(cn) {
            if !val.is_null() {
                obj.insert("minecraft:custom_name".to_string(), val);
            }
        }
    }
    // minecraft:lore — item description lines shown in tooltip
    if let Some(lore) = item_data.component_patch.get::<Lore>() {
        if let Ok(val) = serde_json::to_value(lore) {
            if !val.is_null() {
                obj.insert("minecraft:lore".to_string(), val);
            }
        }
    }
    // minecraft:profile — skull/player-head skin (critical for drills and pets)
    if let Some(profile) = item_data.component_patch.get::<Profile>() {
        if let Ok(val) = serde_json::to_value(profile) {
            if !val.is_null() {
                obj.insert("minecraft:profile".to_string(), val);
            }
        }
    }
    // minecraft:tooltip_display — hidden_components list
    if let Some(tooltip) = item_data.component_patch.get::<TooltipDisplay>() {
        if let Ok(val) = serde_json::to_value(tooltip) {
            if !val.is_null() {
                obj.insert("minecraft:tooltip_display".to_string(), val);
            }
        }
    }
    obj
}

fn should_suppress_component_patch_serialization_warning(error: &serde_json::Error) -> bool {
    error.to_string().contains("key must be a string")
}

/// Extract the SkyBlock item tag (ExtraAttributes.id or direct id) from the CustomData component.
/// This bypasses the full component_patch serialization and works even when that fails
/// (e.g., due to enchantment HashMap key serialization issues).
fn extract_skyblock_tag_from_custom_data(
    item_data: &azalea_inventory::ItemStackData,
) -> Option<String> {
    use azalea_inventory::components::CustomData;
    let custom_data = item_data.component_patch.get::<CustomData>()?;
    // Serialize just the CustomData.nbt compound to JSON and extract the id
    let nbt_val = serde_json::to_value(&custom_data.nbt).ok()?;
    // Try ExtraAttributes.id first, then direct id (cosmetics, skins, etc.)
    nbt_val
        .get("ExtraAttributes")
        .and_then(|ea| ea.get("id"))
        .and_then(|id| id.as_str())
        .or_else(|| nbt_val.get("id").and_then(|id| id.as_str()))
        .map(|s| s.to_string())
}

/// Resolve pet-specific tag from the generic "PET" tag.
/// Pets all share ExtraAttributes.id = "PET". The actual pet type (e.g. "MAMMOTH")
/// is inside the petInfo JSON string at ExtraAttributes.petInfo or custom_data.petInfo.
/// Returns e.g. "PET_MAMMOTH" for Coflnet icon lookup, or the original tag unchanged.
fn resolve_pet_tag(tag: &str, nbt_data: &serde_json::Value) -> String {
    if tag != "PET" {
        return tag.to_string();
    }
    // Try to extract petInfo from various NBT paths
    let pet_info_str = nbt_data.get("minecraft:custom_data").and_then(|cd| {
        // Path: custom_data.nbt.ExtraAttributes.petInfo
        cd.get("nbt")
            .and_then(|n| n.get("ExtraAttributes"))
            .and_then(|ea| ea.get("petInfo"))
            .and_then(|p| p.as_str())
            // Fallback: custom_data.ExtraAttributes.petInfo
            .or_else(|| {
                cd.get("ExtraAttributes")
                    .and_then(|ea| ea.get("petInfo"))
                    .and_then(|p| p.as_str())
            })
            // Fallback: custom_data.petInfo (direct)
            .or_else(|| cd.get("petInfo").and_then(|p| p.as_str()))
    });
    if let Some(info_str) = pet_info_str {
        if let Ok(info) = serde_json::from_str::<serde_json::Value>(info_str) {
            if let Some(pet_type) = info.get("type").and_then(|t| t.as_str()) {
                return format!("PET_{}", pet_type);
            }
        }
    }
    tag.to_string()
}

/// Rebuild and cache the player-inventory JSON from the bot's current menu.
///
/// Called after every ContainerSetContent / ContainerSetSlot so that
/// `BotClient::get_cached_inventory_json()` always returns fresh data.
/// The serialised format matches TypeScript `JSON.stringify(bot.inventory)`.
fn rebuild_cached_inventory_json(bot: &Client, state: &BotClientState) {
    let menu = bot.menu().expect("client inventory unavailable");
    let all_slots = menu.slots();
    let player_range = menu.player_slots_range();

    let mut slots_array: Vec<serde_json::Value> = vec![serde_json::Value::Null; 46];
    let mut slot_descriptions: Vec<String> = Vec::new();

    for (i, item) in all_slots[player_range].iter().enumerate() {
        let mineflayer_slot = 9 + i;
        if mineflayer_slot > 44 {
            break;
        }
        if item.is_empty() {
            slots_array[mineflayer_slot] = serde_json::Value::Null;
        } else {
            let item_type = item.kind() as u32;
            let nbt_data = if let Some(item_data) = item.as_present() {
                extract_item_nbt_components(item_data)
            } else {
                serde_json::Value::Null
            };
            // Use minecraft registry ID (e.g. "minecraft:player_head")
            // COFL expects registry IDs. ItemKind::to_string() already includes the prefix.
            let item_name = item.kind().to_string();
            // Also include the display name for COFL item identification
            let display_name = get_item_display_name_from_slot(item).unwrap_or_default();
            // Log display name status for debugging; items without a displayName will fall
            // back to the registry name (e.g. minecraft:prismarine_shard) in createAuction.
            if display_name.is_empty() {
                debug!(
                    "[Inventory] slot {}: {}x {} — no displayName (NBT keys: {})",
                    mineflayer_slot,
                    item.count(),
                    item_name,
                    nbt_data
                        .as_object()
                        .map(|o| o.keys().cloned().collect::<Vec<_>>().join(", "))
                        .unwrap_or_default()
                );
            }
            let display_label = if display_name.is_empty() {
                "no-name"
            } else {
                &display_name
            };
            slot_descriptions.push(format!(
                "slot {}: {}x {} ({})",
                mineflayer_slot,
                item.count(),
                item_name,
                display_label
            ));
            let mut slot_obj = serde_json::json!({
                "type": item_type,
                "count": item.count(),
                "metadata": 0,
                "nbt": nbt_data,
                "name": item_name,
                "slot": mineflayer_slot
            });
            if !display_name.is_empty() {
                slot_obj
                    .as_object_mut()
                    .expect("slot_obj should be a JSON object")
                    .insert(
                        "displayName".to_string(),
                        serde_json::Value::String(display_name),
                    );
            }
            // Add colored display name (with §-codes) for rarity-colored tooltip title
            if let Some(colored_name) = get_item_display_name_with_colors_from_slot(item) {
                slot_obj
                    .as_object_mut()
                    .expect("slot_obj should be a JSON object")
                    .insert(
                        "displayNameColored".to_string(),
                        serde_json::Value::String(colored_name),
                    );
            }
            // Extract SkyBlock item tag for icon lookup.
            // The NBT path differs between the extraction paths:
            //   full component_patch: nbt["minecraft:custom_data"]["nbt"]["ExtraAttributes"]["id"]
            //   fallback (individual components): nbt["minecraft:custom_data"]["ExtraAttributes"]["id"]
            //   direct id (cosmetics etc.): nbt["minecraft:custom_data"]["id"]
            //   direct id under nbt wrapper: nbt["minecraft:custom_data"]["nbt"]["id"]
            let tag_from_json = nbt_data
                .get("minecraft:custom_data")
                .and_then(|cd| {
                    // Try full component_patch path first (has extra "nbt" wrapper)
                    cd.get("nbt")
                        .and_then(|n| n.get("ExtraAttributes"))
                        .and_then(|ea| ea.get("id"))
                        .and_then(|id| id.as_str())
                        // Fallback path puts ExtraAttributes directly under custom_data
                        .or_else(|| {
                            cd.get("ExtraAttributes")
                                .and_then(|ea| ea.get("id"))
                                .and_then(|id| id.as_str())
                        })
                        // Direct id under nbt wrapper (no ExtraAttributes)
                        .or_else(|| {
                            cd.get("nbt")
                                .and_then(|n| n.get("id"))
                                .and_then(|id| id.as_str())
                        })
                        // Direct id under custom_data (cosmetics, skins, etc.)
                        .or_else(|| cd.get("id").and_then(|id| id.as_str()))
                })
                .map(|s| s.to_string());

            // If JSON extraction failed, try extracting directly from the CustomData component
            let tag = tag_from_json.or_else(|| {
                if let Some(item_data) = item.as_present() {
                    extract_skyblock_tag_from_custom_data(item_data)
                } else {
                    None
                }
            });

            // Resolve pet-specific tags (PET → PET_MAMMOTH etc.)
            let tag = tag.map(|t| resolve_pet_tag(&t, &nbt_data));

            if let Some(ref tag_str) = tag {
                slot_obj
                    .as_object_mut()
                    .expect("slot_obj should be a JSON object")
                    .insert(
                        "tag".to_string(),
                        serde_json::Value::String(tag_str.clone()),
                    );
            }
            // Add lore lines with §-color codes for colorful tooltip display in the web panel.
            let lore_lines = get_item_lore_with_colors_from_slot(item);
            if !lore_lines.is_empty() {
                slot_obj
                    .as_object_mut()
                    .expect("slot_obj is a JSON object created via json! macro")
                    .insert(
                        "lore".to_string(),
                        serde_json::Value::Array(
                            lore_lines
                                .into_iter()
                                .map(serde_json::Value::String)
                                .collect(),
                        ),
                    );
            }
            slots_array[mineflayer_slot] = slot_obj;
        }
    }

    debug!(
        "[Inventory] Rebuilt cache: {} non-empty slots — {}",
        slot_descriptions.len(),
        slot_descriptions.join(", ")
    );

    // Update cached empty-slot count.  The player inventory occupies mineflayer slots 9..44.
    // Count nulls in slots_array which correspond to empty (air) slots.
    let empty_count = (9..=44usize)
        .filter(|&s| slots_array.get(s).map(|v| v.is_null()).unwrap_or(true))
        .count() as u8;
    let prev = state
        .cached_empty_player_slots
        .swap(empty_count, Ordering::Relaxed);
    if prev != empty_count {
        debug!("[Inventory] Empty player slots: {} → {}", prev, empty_count);
    }
    // Auto-clear a stale inventory_full flag when inventory clearly has space.
    // This handles manual instasells, external trades, and any other action that
    // frees inventory without going through the bot's InstaSell flow.
    if empty_count >= MIN_FREE_SLOTS_FOR_BUY && state.inventory_full.load(Ordering::Relaxed) {
        info!(
            "[Inventory] Clearing stale inventory_full flag — {} empty slots detected",
            empty_count
        );
        state.inventory_full.store(false, Ordering::Relaxed);
    }

    let inventory_json = serde_json::json!({
        "id": 0,
        "slots": slots_array,
        "inventoryStart": 9,
        "inventoryEnd": 45,
        "hotbarStart": 36,
        "craftingResultSlot": 0,
        "requiresConfirmation": true,
        "selectedItem": serde_json::Value::Null
    });

    if let Ok(json_str) = serde_json::to_string(&inventory_json) {
        *state.cached_inventory_json.write() = Some(json_str);
    }
}

/// Rebuild the cached GUI-window JSON so the web panel "Game View" tab always
/// shows the current state.  Called on:
///   - OpenScreen (new window opened)
///   - ContainerSetContent (window contents fully replaced)
///   - ContainerSetSlot (individual slot updated in current window)
///   - ContainerClose (window closed → clear the cache)
fn rebuild_cached_window_json(bot: &Client, state: &BotClientState) {
    let window_title = state.handlers.current_window_title();
    let window_id_opt = state.handlers.current_window_id();
    let bot_state = format!("{:?}", *state.bot_state.read());

    // If no window is open, store a "no window" JSON
    let (window_id, title) = match (window_id_opt, window_title) {
        (Some(id), Some(t)) => (id, t),
        _ => {
            let json = serde_json::json!({
                "open": false,
                "botState": bot_state,
                "windowId": null,
                "title": null,
                "slots": [],
            });
            if let Ok(s) = serde_json::to_string(&json) {
                *state.cached_window_json.write() = Some(s);
            }
            return;
        }
    };

    // Read ALL window slots (GUI slots + player inventory in the window)
    let menu = bot.menu().expect("client inventory unavailable");
    let all_slots = menu.slots();

    let mut slots_json: Vec<serde_json::Value> = Vec::with_capacity(all_slots.len());
    for (i, item) in all_slots.iter().enumerate() {
        if item.is_empty() {
            slots_json.push(serde_json::json!({
                "slot": i,
                "empty": true,
            }));
        } else {
            let display_name = get_item_display_name_from_slot(item).unwrap_or_default();
            let colored_name = get_item_display_name_with_colors_from_slot(item);
            let item_name = item.kind().to_string();

            // Extract SkyBlock tag for icon lookup
            let nbt_data = if let Some(item_data) = item.as_present() {
                extract_item_nbt_components(item_data)
            } else {
                serde_json::Value::Null
            };

            let tag = nbt_data
                .get("minecraft:custom_data")
                .and_then(|cd| {
                    cd.get("nbt")
                        .and_then(|n| n.get("ExtraAttributes"))
                        .and_then(|ea| ea.get("id"))
                        .and_then(|id| id.as_str())
                        .or_else(|| {
                            cd.get("ExtraAttributes")
                                .and_then(|ea| ea.get("id"))
                                .and_then(|id| id.as_str())
                        })
                        .or_else(|| {
                            cd.get("nbt")
                                .and_then(|n| n.get("id"))
                                .and_then(|id| id.as_str())
                        })
                        .or_else(|| cd.get("id").and_then(|id| id.as_str()))
                })
                .map(|s| s.to_string())
                .or_else(|| {
                    if let Some(item_data) = item.as_present() {
                        extract_skyblock_tag_from_custom_data(item_data)
                    } else {
                        None
                    }
                })
                .map(|t| resolve_pet_tag(&t, &nbt_data));

            let lore_lines = get_item_lore_with_colors_from_slot(item);

            let mut slot_obj = serde_json::json!({
                "slot": i,
                "empty": false,
                "name": item_name,
                "displayName": display_name,
                "count": item.count(),
            });
            if let Some(cn) = colored_name {
                slot_obj.as_object_mut().unwrap().insert(
                    "displayNameColored".to_string(),
                    serde_json::Value::String(cn),
                );
            }
            if let Some(ref t) = tag {
                slot_obj
                    .as_object_mut()
                    .unwrap()
                    .insert("tag".to_string(), serde_json::Value::String(t.clone()));
            }
            if !lore_lines.is_empty() {
                slot_obj.as_object_mut().unwrap().insert(
                    "lore".to_string(),
                    serde_json::Value::Array(
                        lore_lines
                            .into_iter()
                            .map(serde_json::Value::String)
                            .collect(),
                    ),
                );
            }
            slots_json.push(slot_obj);
        }
    }

    let json = serde_json::json!({
        "open": true,
        "botState": bot_state,
        "windowId": window_id,
        "title": title,
        "slotCount": all_slots.len(),
        "slots": slots_json,
    });

    if let Ok(s) = serde_json::to_string(&json) {
        *state.cached_window_json.write() = Some(s);
    }
}

/// Does the "Create Auction" button lore say the profile is at its auction
/// slot cap? Hypixel shows the profile's real cap here, including the +3
/// slots per extra co-op member (14 solo, 17+ for a co-op).
///
/// The old check flagged any lore containing "maximum" or "limit", which
/// false-positived on co-op profiles whose lore mentions the (higher) limit
/// without being at it. Prefer an explicit used/cap count when present, and
/// only fall back to an unambiguous at-cap phrase otherwise.
fn auction_lore_at_limit(lore: &[String]) -> bool {
    let text = lore
        .iter()
        .map(|line| remove_mc_colors(line))
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();

    // "14/17 auctions", "14 / 17 slots", "14 out of 17 auctions".
    static RATIO_RE: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(r"\b([0-9]{1,3})\s*(?:/|out\s+of)\s*([0-9]{1,3})\b").unwrap()
    });
    for line in text.lines() {
        if let Some(caps) = RATIO_RE.captures(line) {
            let ratio = caps.get(0).unwrap().as_str();
            if line.trim() != ratio && !line.contains("auction") && !line.contains("slot") {
                continue;
            }
            let used = caps[1].parse::<u32>().unwrap();
            let cap = caps[2].parse::<u32>().unwrap();
            if (1..=100).contains(&cap) {
                return used >= cap;
            }
        }
    }

    // Split labels: "Auctions: 14" and "Limit: 17" / "Maximum: 17".
    static USED_RE: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(r"(?m)^\s*(?:active\s+)?auctions?(?:\s+(?:created|listed|active))?\s*[:=]\s*(\d{1,3})\b")
            .unwrap()
    });
    static MAX_RE: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(r"(?m)^\s*(?:auction\s+)?(?:slot\s+)?(?:limit|max(?:imum)?(?: number of auctions)?)\s*[:=]\s*(\d{1,3})\b")
            .unwrap()
    });
    static MAX_PHRASE_RE: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(
            r"\b(?:up\s+to|maximum(?:\s+number)?\s+of)\s+(\d{1,3})\s+(?:active\s+)?auctions?\b",
        )
        .unwrap()
    });

    let used = USED_RE
        .captures(&text)
        .and_then(|c| c[1].parse::<u32>().ok())
        .filter(|v| *v <= 100);
    let cap = MAX_RE
        .captures(&text)
        .and_then(|c| c[1].parse::<u32>().ok())
        .or_else(|| {
            MAX_PHRASE_RE
                .captures(&text)
                .and_then(|c| c[1].parse::<u32>().ok())
        })
        .filter(|v| (1..=100).contains(v));
    if let (Some(used), Some(cap)) = (used, cap) {
        return used >= cap;
    }

    auction_limit_rejection(&text.replace('\n', " "))
}

fn auction_limit_rejection(text: &str) -> bool {
    static REJECTION: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(concat!(
            r"\b(?:",
            r"(?:reached|exceeded) (?:your |the )?(?:maximum(?: number)?(?: of)?(?: \d+)?|limit of \d+) (?:active )?auctions?\b",
            r"|(?:reached|exceeded) (?:your |the )?(?:maximum )?auction (?:slot )?(?:count|limit)\b",
            r"|auction (?:slot )?limit (?:has been )?(?:reached|exceeded)\b",
            r"|(?:can't|cannot) (?:create|list) any more\b",
            r"|no more auction slots\b|auction slots (?:are )?full\b",
            r")"
        )).unwrap()
    });
    REJECTION.is_match(text)
}

fn is_auction_limit_chat_message(clean: &str) -> bool {
    let m = clean.trim().to_lowercase();
    (m.starts_with("you ")
        || m.starts_with("you've ")
        || m.starts_with("auction ")
        || m.starts_with("no more "))
        && m.contains("auction")
        && auction_limit_rejection(&m)
}

/// Parse auction slots from the "Manage Auctions" / "My Auctions" GUI window
/// and cache the result so the web panel can display active auctions without
/// calling the Hypixel or Coflnet APIs.
///
/// Each auction slot in Hypixel's "Manage Auctions" window shows:
/// - Display name: the item name (e.g. "§6Enchanted Diamond")
/// - Lore: contains bid/price info, time remaining, and status
///
/// We extract the item name, lore, tag, and parse bid/time/status from lore.
fn build_cached_my_auctions_json(slots: &[azalea_inventory::ItemStack], state: &BotClientState) {
    let mut auctions: Vec<serde_json::Value> = Vec::new();
    // Per-window tallies so the summary line says what the panel will show.
    let (mut n_active, mut n_sold, mut n_expired) = (0usize, 0usize, 0usize);
    let (mut n_grace, mut n_unknown_time) = (0usize, 0usize);

    // Auction slots are typically in the first rows of the chest (slots 0-53).
    // Skip navigation items (like Close, Create Auction, page arrows, etc.)
    for item in slots.iter() {
        if item.is_empty() {
            continue;
        }
        let display_name = match get_item_display_name_from_slot(item) {
            Some(n) => n,
            None => continue,
        };
        let lore = get_item_lore_from_slot(item);
        if lore.is_empty() {
            continue;
        }
        // Colorful lore for web panel tooltip display
        let lore_colored = get_item_lore_with_colors_from_slot(item);

        let combined_lower = lore.join("\n").to_lowercase();

        // Skip GUI buttons/navigation items (no auction indicators at all)
        let is_auction_slot = combined_lower.contains("ends in")
            || combined_lower.contains("buy it now")
            || combined_lower.contains("starting bid")
            || combined_lower.contains("sold")
            || combined_lower.contains("expired")
            || contains_word_ended(&combined_lower)
            || combined_lower.contains("click to claim")
            // A listing still inside its grace period may show only the
            // "Can be bought in 20s" countdown, with no price/"Ends in" line.
            || is_grace_period_lore(&combined_lower);
        if !is_auction_slot {
            continue;
        }

        // Determine status
        let status =
            if combined_lower.contains("sold!") || combined_lower.contains("click to claim") {
                "sold"
            } else if combined_lower.contains("expired") || contains_word_ended(&combined_lower) {
                "expired"
            } else {
                "active"
            };

        // Determine BIN vs Auction
        let bin = combined_lower.contains("buy it now");

        // Extract price from lore (Buy It Now: X coins / Starting bid: X coins / Top bid: X coins)
        let price = extract_price_from_lore(&lore);

        // Extract time remaining
        let time_remaining_secs = if status == "active" {
            extract_time_remaining_from_lore(&lore)
        } else {
            None
        };

        // Hypixel holds a freshly listed auction in a ~20s grace period during
        // which its lore shows "Can be bought in 20s" and carries no "Ends in:"
        // line yet. `unwrap_or(0)` turned that missing value into "0 seconds
        // left", so the web panel rendered brand-new listings as "Expired".
        // Report an unparsable time on an ACTIVE auction as JSON null (unknown)
        // — only a sold/ended auction is genuinely at zero — and pass the grace
        // countdown along so the panel can show what is really happening.
        let grace_secs = if status == "active" {
            extract_grace_seconds_from_lore(&lore)
        } else {
            None
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        let listed_end_ms = price
            .filter(|_| grace_secs.is_some())
            .and_then(|p| listing_end_ms(&display_name, p));
        let (ends_at_ms, buyable_at_ms) =
            auction_deadlines(now_ms, time_remaining_secs, grace_secs, listed_end_ms);
        let time_remaining_json = match ends_at_ms {
            Some(end) => serde_json::json!((end - now_ms) / 1000),
            None if status == "active" => serde_json::Value::Null,
            None => serde_json::json!(0),
        };

        match status {
            "sold" => n_sold += 1,
            "expired" => n_expired += 1,
            _ => n_active += 1,
        }
        if grace_secs.is_some() {
            n_grace += 1;
        }
        if status == "active" && time_remaining_secs.is_none() {
            n_unknown_time += 1;
            if grace_secs.is_none() {
                // An ACTIVE auction whose lore we could parse neither an
                // "Ends in:" nor a grace countdown out of. That is the exact
                // shape that used to render as "Expired", so dump the real lore
                // — Hypixel's wording is the only thing that can tell us which
                // pattern to add next, and it is unreachable from a bug report.
                warn!(
                    "[MyAuctions] Active auction with UNPARSABLE time — please report this lore. item={:?} lore={:?}",
                    remove_mc_colors(&display_name),
                    lore,
                );
            } else {
                debug!(
                    "[MyAuctions] '{}' is in its listing grace period ({}s until buyable)",
                    remove_mc_colors(&display_name),
                    grace_secs.unwrap_or(0),
                );
            }
        }

        // Extract tag for icon lookup
        let tag = if let Some(item_data) = item.as_present() {
            let nbt_data = extract_item_nbt_components(item_data);
            let raw_tag = nbt_data
                .get("minecraft:custom_data")
                .and_then(|cd| {
                    cd.get("nbt")
                        .and_then(|n| n.get("ExtraAttributes"))
                        .and_then(|ea| ea.get("id"))
                        .and_then(|id| id.as_str())
                        .or_else(|| {
                            cd.get("ExtraAttributes")
                                .and_then(|ea| ea.get("id"))
                                .and_then(|id| id.as_str())
                        })
                        .or_else(|| {
                            cd.get("nbt")
                                .and_then(|n| n.get("id"))
                                .and_then(|id| id.as_str())
                        })
                        .or_else(|| cd.get("id").and_then(|id| id.as_str()))
                })
                .map(|s| s.to_string())
                .or_else(|| extract_skyblock_tag_from_custom_data(item_data));
            // Resolve pet-specific tags (PET → PET_MAMMOTH etc.)
            raw_tag.map(|t| resolve_pet_tag(&t, &nbt_data))
        } else {
            None
        };

        let mut entry = serde_json::json!({
            "item_name": remove_mc_colors(&display_name),
            "status": status,
            "bin": bin,
            "starting_bid": price.unwrap_or(0),
            "highest_bid": 0,
            "lore": lore_colored,
            "time_remaining_seconds": time_remaining_json,
            "buyable_in_seconds": grace_secs,
            "ends_at_ms": ends_at_ms,
            "buyable_at_ms": buyable_at_ms,
        });

        // Add colored item name (with §-codes) for rarity-colored tooltip title
        if let Some(colored_name) = get_item_display_name_with_colors_from_slot(item) {
            entry.as_object_mut().unwrap().insert(
                "item_name_colored".to_string(),
                serde_json::Value::String(colored_name),
            );
        }

        if let Some(tag_str) = &tag {
            entry.as_object_mut().unwrap().insert(
                "tag".to_string(),
                serde_json::Value::String(tag_str.clone()),
            );
        }

        auctions.push(entry);
    }

    info!(
        "[MyAuctions] Cached {} auction entries from Manage Auctions window \
         (active {} / sold {} / expired {}; {} in listing grace period, {} with unknown time left)",
        auctions.len(),
        n_active,
        n_sold,
        n_expired,
        n_grace,
        n_unknown_time,
    );

    if let Ok(json_str) = serde_json::to_string(&auctions) {
        *state.cached_my_auctions_json.write() = Some(json_str);
    }
}

/// Extract a price value from lore lines.
/// Looks for patterns like "Buy It Now: 1,234,567 coins" or "Starting bid: 100 coins"
/// or "Top bid: 5,000 coins"
fn extract_price_from_lore(lore: &[String]) -> Option<i64> {
    for line in lore {
        let clean = remove_mc_colors(line).to_lowercase();
        // Match various price patterns
        for prefix in &["buy it now:", "starting bid:", "top bid:", "sold for:"] {
            if let Some(rest) = clean.strip_prefix(prefix) {
                let num_str: String = rest
                    .chars()
                    .filter(|c| c.is_ascii_digit() || *c == ',')
                    .collect::<String>()
                    .replace(',', "");
                if let Ok(n) = num_str.parse::<i64>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// When each of our BINs went up, keyed by [`listing_key`]: (listed_at_ms,
/// duration_hours). Lets the Manage Auctions snapshot give a listing that is
/// still in its grace period (no "Ends in:" line yet) a real end time.
static LISTING_TIMES: Lazy<parking_lot::Mutex<HashMap<String, (i64, u64)>>> =
    Lazy::new(|| parking_lot::Mutex::new(HashMap::new()));

fn listing_key(item_name: &str, price: i64) -> String {
    format!(
        "{}|{}",
        remove_mc_colors(item_name).trim().to_lowercase(),
        price
    )
}

fn note_listing_time(item_name: &str, price: i64, duration_hours: u64, now_ms: i64) {
    let mut map = LISTING_TIMES.lock();
    map.retain(|_, (at, hours)| *at + (*hours as i64) * 3_600_000 > now_ms);
    map.insert(listing_key(item_name, price), (now_ms, duration_hours));
}

/// End time (unix ms) of a listing we saw go up, if we did.
fn listing_end_ms(item_name: &str, price: i64) -> Option<i64> {
    LISTING_TIMES
        .lock()
        .get(&listing_key(item_name, price))
        .map(|(at, hours)| at + (*hours as i64) * 3_600_000)
}

/// Absolute unix-ms times for one Manage Auctions entry, stamped at snapshot
/// time so the web panel can count down between snapshots instead of showing
/// the values frozen at the last look. Returns (ends_at_ms, buyable_at_ms).
/// `listed_end_ms` is the fallback end for a grace-period listing whose lore
/// has no "Ends in:" line yet.
fn auction_deadlines(
    now_ms: i64,
    time_remaining_secs: Option<i64>,
    grace_secs: Option<i64>,
    listed_end_ms: Option<i64>,
) -> (Option<i64>, Option<i64>) {
    let ends_at = time_remaining_secs
        .map(|s| now_ms + s * 1000)
        .or(listed_end_ms.filter(|_| grace_secs.is_some()));
    (ends_at, grace_secs.map(|g| now_ms + g * 1000))
}

/// True when a lowercased, color-stripped lore blob shows Hypixel's post-listing
/// grace period ("Can be bought in 20s"), during which the auction exists but
/// nobody may buy it yet.
fn is_grace_period_lore(combined_lower: &str) -> bool {
    combined_lower.contains("can be bought in")
        // Hypixel's current wording (2026-11): "Can buy in: 18s".
        || combined_lower.contains("can buy in")
        || combined_lower.contains("buyable in")
        || combined_lower.contains("purchasable in")
}

/// Seconds left in the post-listing grace period, if the lore is showing one.
/// Returns `None` for an ordinary listing that is already buyable.
fn extract_grace_seconds_from_lore(lore: &[String]) -> Option<i64> {
    for line in lore {
        let clean = remove_mc_colors(line).to_lowercase();
        if !is_grace_period_lore(&clean) {
            continue;
        }
        // Parse from the countdown onward so a price earlier on the line (e.g.
        // "Buy it now: 20,000 coins — can be bought in 5s") can't be read as a
        // duration.
        let tail = clean
            .find("bought in")
            .or_else(|| clean.find("buyable in"))
            .or_else(|| clean.find("purchasable in"))
            .or_else(|| clean.find("can buy in"))
            .map(|i| &clean[i..])
            .unwrap_or(&clean);
        if let Some(secs) = parse_bed_remaining_secs_from_text(tail) {
            return Some(secs as i64);
        }
    }
    None
}

/// Extract time remaining from lore lines.
/// Looks for patterns like "Ends in: 1d 2h 30m" or "Ends in: 45m 20s"
fn extract_time_remaining_from_lore(lore: &[String]) -> Option<i64> {
    static RE_DAYS: Lazy<regex::Regex> = Lazy::new(|| regex::Regex::new(r"(\d+)\s*d").unwrap());
    static RE_HOURS: Lazy<regex::Regex> = Lazy::new(|| regex::Regex::new(r"(\d+)\s*h").unwrap());
    static RE_MINS: Lazy<regex::Regex> =
        Lazy::new(|| regex::Regex::new(r"(\d+)\s*m(?:[^s]|$)").unwrap());
    static RE_SECS: Lazy<regex::Regex> = Lazy::new(|| regex::Regex::new(r"(\d+)\s*s").unwrap());

    for line in lore {
        let clean = remove_mc_colors(line).to_lowercase();
        if !clean.contains("ends in") {
            continue;
        }
        let mut total_secs: i64 = 0;
        if let Some(caps) = RE_DAYS.captures(&clean) {
            if let Some(d) = caps.get(1) {
                total_secs += d.as_str().parse::<i64>().unwrap_or(0) * 86400;
            }
        }
        if let Some(caps) = RE_HOURS.captures(&clean) {
            if let Some(h) = caps.get(1) {
                total_secs += h.as_str().parse::<i64>().unwrap_or(0) * 3600;
            }
        }
        if let Some(caps) = RE_MINS.captures(&clean) {
            if let Some(m) = caps.get(1) {
                total_secs += m.as_str().parse::<i64>().unwrap_or(0) * 60;
            }
        }
        if let Some(caps) = RE_SECS.captures(&clean) {
            if let Some(s) = caps.get(1) {
                total_secs += s.as_str().parse::<i64>().unwrap_or(0);
            }
        }
        if total_secs > 0 {
            return Some(total_secs);
        }
    }
    None
}

fn bazaar_order_log_path() -> std::path::PathBuf {
    match std::env::current_exe() {
        Ok(exe) => exe
            .parent()
            .map(|p| p.join("bazaar_orders.log"))
            .unwrap_or_else(|| std::path::PathBuf::from("bazaar_orders.log")),
        Err(_) => std::path::PathBuf::from("bazaar_orders.log"),
    }
}

/// Persist a placed bazaar order for later stale-order checks in ManageOrders.
fn log_bazaar_order_placed(is_buy: bool, item_name: &str, total_value: f64) {
    use std::io::Write;
    let side = if is_buy { "buy" } else { "sell" };
    let normalized_item = normalize_bazaar_order_text(item_name);
    if normalized_item.is_empty() {
        return;
    }
    let line = format!(
        "{}|{}|{}|{:.0}\n",
        chrono::Utc::now().timestamp(),
        side,
        normalized_item,
        total_value
    );
    let log_path = bazaar_order_log_path();
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        Ok(mut f) => {
            if let Err(e) = f.write_all(line.as_bytes()) {
                warn!("[ManageOrders] Failed to append bazaar_orders.log: {}", e);
            }
        }
        Err(e) => warn!("[ManageOrders] Failed to open bazaar_orders.log: {}", e),
    }
}

/// Returns (timestamp, total_value_coins) for the most recent matching logged order.
/// Old log entries without a value field default to 1_000_000.0 (1M coins) for backward compat.
fn last_logged_order_info(is_buy: bool, item_name: &str) -> Option<(i64, f64)> {
    let target_side = if is_buy { "buy" } else { "sell" };
    let target_item = normalize_bazaar_order_text(item_name);
    if target_item.is_empty() {
        return None;
    }
    let content = std::fs::read_to_string(bazaar_order_log_path()).ok()?;
    for line in content.lines().rev() {
        let mut parts = line.splitn(4, '|');
        let ts = parts.next()?.parse::<i64>().ok()?;
        let side = parts.next()?.trim();
        let item = parts.next()?.trim();
        if side == target_side && item == target_item {
            let total_value = parts
                .next()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .unwrap_or(1_000_000.0); // backward compat: old entries default to 1M
            return Some((ts, total_value));
        }
    }
    None
}

#[cfg(test)]
fn last_logged_order_timestamp(is_buy: bool, item_name: &str) -> Option<i64> {
    last_logged_order_info(is_buy, item_name).map(|(ts, _)| ts)
}

/// Minimum age (seconds) an order must exist before it can be cancelled.
/// Cancelling orders that have only existed for a minute or two is wasteful —
/// give them at least 5 minutes to fill.
const MIN_ORDER_AGE_BEFORE_CANCEL_SECS: u64 = 300; // 5 minutes

fn should_cancel_open_order_due_to_age(
    order_identity: Option<(bool, String)>,
    cancel_minutes_per_million: u64,
) -> bool {
    if cancel_minutes_per_million == 0 {
        return false;
    }
    let (is_buy, item_name) = match order_identity {
        Some(identity) => identity,
        None => return false,
    };
    let (last_logged, total_value) = match last_logged_order_info(is_buy, &item_name) {
        Some(info) => info,
        // No log entry for this order — it was placed before tracking started
        // or the log was cleared.  We cannot determine the age, so err on the
        // side of caution and leave the order alone.  It will be cleaned up
        // on the next startup (cancel_open mode) or when the log is populated.
        None => return false,
    };
    let now = chrono::Utc::now().timestamp();
    let age_secs = if now > last_logged {
        (now - last_logged) as u64
    } else {
        0
    };
    // Never cancel orders younger than 5 minutes — give them time to fill.
    if age_secs < MIN_ORDER_AGE_BEFORE_CANCEL_SECS {
        return false;
    }
    // Scale cancel timeout by total order value: minutes_per_million * (total_value / 1_000_000)
    // Floor at 1.0M so orders under 1M coins still get the base cancel_minutes_per_million
    // timeout (e.g. a 100K order with 5m/M → 5 min, not 0.5 min).
    let millions = (total_value / 1_000_000.0).max(1.0);
    let cancel_secs = (cancel_minutes_per_million as f64 * millions * 60.0) as u64;
    age_secs >= cancel_secs
}

/// Returns true if the order has a known placement time that is less than
/// `MIN_ORDER_AGE_BEFORE_CANCEL_SECS` ago.  Used to protect recently-placed
/// orders from cancellation even in cancel_open (startup) mode.
/// Returns false when the identity is unknown or no log entry exists (cannot
/// determine age → assume old enough).
fn is_order_below_min_cancel_age(order_identity: &Option<(bool, String)>) -> bool {
    let (is_buy, item_name) = match order_identity {
        Some(ref id) => (id.0, id.1.as_str()),
        None => return false,
    };
    match last_logged_order_info(is_buy, item_name) {
        Some((last_logged, _)) => {
            let now = chrono::Utc::now().timestamp();
            let age_secs = if now > last_logged {
                (now - last_logged) as u64
            } else {
                0
            };
            age_secs < MIN_ORDER_AGE_BEFORE_CANCEL_SECS
        }
        None => false,
    }
}

/// Append an unclaimed bazaar order to `pending_claims.log` with an RFC 3339 timestamp.
/// Called when inventory is full and a filled order cannot be collected.
/// The log can be reviewed later to know which orders need manual collection.
fn log_pending_claim(order_name: &str) {
    use std::io::Write;
    let timestamp = chrono::Utc::now().to_rfc3339();
    let line = format!("{} {}\n", timestamp, order_name);
    let log_path = match std::env::current_exe() {
        Ok(exe) => exe
            .parent()
            .map(|p| p.join("pending_claims.log"))
            .unwrap_or_else(|| std::path::PathBuf::from("pending_claims.log")),
        Err(_) => std::path::PathBuf::from("pending_claims.log"),
    };
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        Ok(mut f) => {
            let _ = f.write_all(line.as_bytes());
        }
        Err(e) => warn!("[ManageOrders] Failed to write pending_claims.log: {}", e),
    }
    warn!(
        "[ManageOrders] Logged unclaimed order \"{}\" to {:?}",
        order_name, log_path
    );
}

/// Count the number of empty (air) slots in the player's inventory (36 slots).
/// Used to verify whether inventory is actually full before skipping BUY orders.
fn count_empty_player_slots(bot: &Client) -> usize {
    let menu = bot.menu().expect("client inventory unavailable");
    let all_slots = menu.slots();
    let player_range = menu.player_slots_range();
    let player_slots = &all_slots[player_range];
    player_slots.iter().filter(|s| s.is_empty()).count()
}

/// Click a window slot via raw TCP, matching the transport used by
/// `send_raw_close` so that click → close ordering is preserved on the wire.
/// Previously this used `bot.write_packet()` (ECS trigger pipeline) which
/// queued the click *behind* an `apply_deferred` boundary, while
/// `send_raw_close` wrote directly to TCP — causing the close to reach the
/// server before the click, silently discarding Claim All / Collect actions.
///
/// The cursor and slot in the prediction always come from the live, server
/// confirmed inventory. Never pass in an item the bot believes it holds: in
/// Create BIN Auction, Hypixel moves the clicked item into slot 13 and clears
/// the cursor before the price setter is clicked, and the old "carrying" click
/// reported that item as carried on every listing, which no vanilla client
/// can send.
async fn click_window_slot(
    bot: &Client,
    last_window_id: &Arc<RwLock<u8>>,
    window_id: u8,
    slot: i16,
) {
    // Window 0 is the player's own inventory — always valid, no container guard.
    // For all GUI containers, refuse to click if a newer window has replaced this one;
    // clicking a closed/stale container is physically impossible for a real player and
    // is a known Hypixel anti-cheat trigger.
    if window_id != 0 && *last_window_id.read() != window_id {
        warn!(
            "Blocked stale window click: attempted slot {} in window {} but current window is {}",
            slot,
            window_id,
            *last_window_id.read()
        );
        return;
    }
    send_raw_click(bot, window_id, slot);
}

/// Apply the vanilla chat-box rules to an outgoing command, logging when that
/// changed it: the caller handed over text a real client cannot send, which
/// Hypixel answers with an "Illegal characters in chat" kick.
fn vanilla_command(content: &str) -> String {
    let clean = crate::utils::vanilla_chat_text(content);
    if clean != content {
        warn!(
            "[Chat] Rewrote {:?} to {:?}: a vanilla client cannot send that text",
            content, clean
        );
    }
    clean
}

/// Send a chat command via `write_packet(ServerboundChatCommand)`, which uses
/// the ECS trigger/observer path.  This is fine for non-critical commands.
///
/// `content` should include the leading `/` (e.g. `"/viewauction <uuid>"`).
/// The function strips it before putting the command string into the packet.
/// Text a vanilla client cannot send (`§`, control characters) is removed first.
fn send_chat_command(bot: &Client, content: &str) {
    let content = vanilla_command(content);
    let command = content.strip_prefix('/').unwrap_or_else(|| {
        debug!(
            "send_chat_command called without leading '/' — sending as-is: {}",
            content
        );
        content.as_str()
    });
    // azalea drops a game packet outside game state and logs it under its own
    // (muted) target. Say so here: the caller believes the command went out.
    if let Some(state) = connection_state(bot).filter(|s| *s != ConnectionProtocol::Game) {
        info!("[Command] Not sending /{command}: the connection is in {state:?}, not game");
        return;
    }
    bot.write_packet(ServerboundChatCommand {
        command: command.to_string(),
    });
}

/// Send a chat command directly to the TCP socket via `with_raw_connection_mut`,
/// completely bypassing the ECS command queue and trigger/observer pipeline.
///
/// `write_packet` queues a Bevy Trigger that is applied during `apply_deferred`,
/// meaning the packet only reaches TCP when the ECS schedule processes commands.
/// By writing to `RawConnection` directly, the packet is serialized and pushed
/// into the TCP write buffer **immediately**, shaving off the entire ECS cycle
/// overhead.  Use this for time-critical packets like `/viewauction`, buy clicks,
/// and confirm clicks on the auction purchase path.
///
/// `content` should include the leading `/` (e.g. `"/viewauction <uuid>"`).
/// Generation counter for the live-RTT pinger. Each `Event::Login` bumps it and
/// spawns a fresh pinger bound to that generation; the loop exits when a newer
/// login supersedes it, guaranteeing exactly one active pinger on a fresh client
/// handle across reconnects.
static PINGER_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Hypixel moves a player between its servers by sending the connection back
/// into the configuration protocol (lobby to SkyBlock, island to hub). A
/// vanilla client swaps to a configuration listener then and sends no game
/// packet until `finish_configuration`. A game packet written in that window
/// reaches the server under the configuration packet table, which no vanilla
/// client can produce. Every raw write checks the state here first.
fn raw_game_write_allowed(state: ConnectionProtocol, what: &str) -> bool {
    if state == ConnectionProtocol::Game {
        return true;
    }
    info!("[RawWrite] Not sending {what}: the connection is in {state:?}, not game");
    false
}

/// The protocol state of the live connection, `None` without one.
fn connection_state(bot: &Client) -> Option<ConnectionProtocol> {
    let state = std::cell::Cell::new(None);
    let _ = bot.with_raw_connection_mut(|raw_conn| state.set(Some(raw_conn.state)));
    state.get()
}

/// A configuration phase that has not finished after this long never will:
/// healthy Hypixel transfers finish within about 8 s, resource pack included,
/// while the stalled ones observed (11-16 to 11-20) left the bot deaf until the
/// island guard restarted it about 8 minutes later. A fresh login has reached
/// SkyBlock every time.
const CONFIG_STALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
enum ConfigStall {
    /// In game: the pinger may send.
    InGame,
    /// Not in game, not yet past the limit (or no connection at all).
    Waiting,
    /// In configuration for at least [`CONFIG_STALL_LIMIT`].
    Stuck(std::time::Duration),
}

#[derive(Default)]
struct ConfigStallWatchdog {
    config_since: Option<std::time::Instant>,
}

impl ConfigStallWatchdog {
    fn observe(
        &mut self,
        state: Option<ConnectionProtocol>,
        now: std::time::Instant,
    ) -> ConfigStall {
        match state {
            Some(ConnectionProtocol::Game) => {
                self.config_since = None;
                ConfigStall::InGame
            }
            Some(ConnectionProtocol::Configuration) => {
                let since = *self.config_since.get_or_insert(now);
                let stuck_for = now.saturating_duration_since(since);
                if stuck_for >= CONFIG_STALL_LIMIT {
                    ConfigStall::Stuck(stuck_for)
                } else {
                    ConfigStall::Waiting
                }
            }
            _ => {
                self.config_since = None;
                ConfigStall::Waiting
            }
        }
    }
}

/// Send a vanilla F3+3 ping (`ServerboundPingRequest`) on the live connection,
/// recording the token/send-time so the `PongResponse` handler can measure RTT.
/// Bypasses the ECS queue via the raw connection for an accurate timestamp.
fn send_ping_request(bot: &Client) {
    use azalea_protocol::packets::game::s_ping_request::ServerboundPingRequest;
    if let Err(error) = bot.with_raw_connection_mut(|mut raw_conn| {
        if !raw_game_write_allowed(raw_conn.state, "ping request") {
            return;
        }
        // Start the RTT clock only for a ping that is actually sent.
        let token = crate::hypixel_ping::ping_request_started();
        if let Err(e) = raw_conn.write(ServerboundPingRequest { time: token }) {
            debug!("ping request write failed: {e}");
        }
    }) {
        debug!("Cannot send ping without an active connection: {error}");
    }
}

fn send_raw_chat_command(bot: &Client, content: &str) {
    let content = vanilla_command(content);
    let command = content.strip_prefix('/').unwrap_or_else(|| {
        debug!(
            "send_raw_chat_command called without leading '/' — sending as-is: {}",
            content
        );
        content.as_str()
    });
    let cmd_packet = ServerboundChatCommand {
        command: command.to_string(),
    };
    if let Err(error) = bot.with_raw_connection_mut(|mut raw_conn| {
        if !raw_game_write_allowed(raw_conn.state, "chat command") {
            return;
        }
        if let Err(e) = raw_conn.write(cmd_packet) {
            error!("raw chat command write failed: {e}");
        }
    }) {
        error!("Cannot send raw chat command without an active connection: {error}");
    }
}

/// Opt-out switch for the legacy zeroed click packet, for A/B testing on a
/// throwaway account. `BAF_VANILLA_CLICK=0` reproduces the old behaviour.
static LEGACY_CLICK_SHAPE: Lazy<bool> =
    Lazy::new(|| matches!(std::env::var("BAF_VANILLA_CLICK").as_deref(), Ok("0")));

/// `(state_id, carried, clicked_slot)` for a click packet.
type ClickState = (
    u32,
    azalea_inventory::ItemStack,
    azalea_inventory::ItemStack,
);

/// Snapshot the live container state a click packet has to agree with.
///
/// Returns `None` when the inventory component is not there yet (before login),
/// which falls back to the legacy packet shape.
///
/// The ECS read guard is dropped here on purpose: `with_raw_connection_mut`
/// takes a write lock on the same `RwLock` and would deadlock if it were held.
fn live_container_state(bot: &Client, slot: i16) -> Option<ClickState> {
    use azalea::entity::inventory::Inventory;
    bot.component::<Inventory>().ok().map(|inv| {
        (
            inv.state_id,
            inv.carried.clone(),
            inv.menu()
                .slots()
                .get(slot as usize)
                .cloned()
                .unwrap_or(azalea_inventory::ItemStack::Empty),
        )
    })
}

/// The id of the container the client has open (0 = none) and the lowercased
/// item kind in `slot` of that container ("air" when empty), read from one ECS
/// snapshot so the two always belong to the same window.
///
/// Returns `None` before the inventory exists (before login).
fn open_menu_slot_kind(bot: &Client, slot: usize) -> Option<(i32, String)> {
    use azalea::entity::inventory::Inventory;
    bot.component::<Inventory>().ok().map(|inv| {
        let kind = inv
            .menu()
            .slots()
            .get(slot)
            .map(|s| {
                if s.is_empty() {
                    "air".to_string()
                } else {
                    s.kind().to_string().to_lowercase()
                }
            })
            .unwrap_or_else(|| "air".to_string());
        (inv.id, kind)
    })
}

/// How the open container moved away from the auction view the bed-timing
/// loop is clicking in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BedWindowChange {
    /// The server opened another window over it: a bed click that landed
    /// after the grace period opened Confirm Purchase.
    Replaced,
    /// The server closed it and no container is open.
    Closed,
}

/// `None` while `open_id` is still the auction view `bed_window`.
fn bed_window_change(open_id: i32, bed_window: u8) -> Option<BedWindowChange> {
    if open_id == bed_window as i32 {
        None
    } else if open_id == 0 {
        Some(BedWindowChange::Closed)
    } else {
        Some(BedWindowChange::Replaced)
    }
}

/// The changed slots and cursor a vanilla client sends for a left click on
/// `slot` of `window_id`.
///
/// For the open menu this is vanilla's own prediction: the click is simulated
/// on what the client shows, which is the server's state plus earlier clicks
/// the server has not answered yet, and the result is remembered for the next
/// click. So a second click on a grace-period bed before Hypixel resyncs
/// reports the bed going back into slot 31, the way a real client does,
/// instead of a second "slot 31 emptied, bed on the cursor".
///
/// A click on a window that is not open yet (the skip pre-click into Confirm
/// Purchase) has no vanilla equivalent. It keeps the single-pickup shape built
/// from the server's state of the open menu, and predicts nothing.
///
/// Returns `None` before the inventory exists (before login), which falls
/// back to the legacy packet shape.
fn predicted_left_click(
    ecs: &mut bevy_ecs::world::World,
    entity: bevy_ecs::entity::Entity,
    window_id: u8,
    slot: i16,
) -> Option<azalea_client::inventory::PredictedClick> {
    use azalea::entity::inventory::Inventory;
    use azalea_client::inventory::{predict_click, ClickPrediction, PredictedClick};
    use azalea_inventory::operations::{ClickOperation, PickupClick};
    use azalea_inventory::ItemStack;

    let mut query = ecs.query::<(&Inventory, Option<&mut ClickPrediction>)>();
    let (inventory, prediction) = query.get_mut(ecs, entity).ok()?;
    Some(match prediction {
        Some(mut prediction) if inventory.id == window_id as i32 => predict_click(
            inventory,
            &mut prediction,
            &ClickOperation::Pickup(PickupClick::Left {
                slot: Some(slot as u16),
            }),
            &Default::default(),
        ),
        _ => {
            let clicked = inventory
                .menu()
                .slots()
                .get(slot as usize)
                .cloned()
                .unwrap_or(ItemStack::Empty);
            let pickup = matches!(inventory.carried, ItemStack::Empty) && clicked.is_present();
            PredictedClick {
                state_id: inventory.state_id,
                changed_slots: if pickup {
                    vec![(slot as u16, ItemStack::Empty)]
                } else {
                    Vec::new()
                },
                carried: if pickup {
                    clicked
                } else {
                    inventory.carried.clone()
                },
            }
        }
    })
}

/// Monotonic milliseconds since process start.
fn mono_ms() -> u64 {
    static START: Lazy<std::time::Instant> = Lazy::new(std::time::Instant::now);
    START.elapsed().as_millis() as u64
}

/// Minimum spacing between two container clicks that are allowed to reach the
/// server.
///
/// A vanilla client flushes its packet queue on the client tick, so two clicks
/// closer together than one tick (50ms), or two clicks inside one flush, cannot
/// be produced by the game client. 60 leaves headroom. This is a *timing*
/// impossibility: no amount of correct packet content hides it.
///
/// **Off by default.** Bed timing pays for every millisecond here, and there is
/// no observation showing a fast click caused a ban; the click-spacing argument
/// is about what a reviewing human concludes, not about an automatic rule. So
/// the floor is opt-in: set `BAF_CLICK_GAP_MS=60` (or higher) to enforce it,
/// leave it unset for today's behaviour. The counters run either way, so the
/// size of the trade is measurable before you take it.
fn click_gap_floor_ms() -> u64 {
    static FLOOR: Lazy<u64> = Lazy::new(|| {
        std::env::var("BAF_CLICK_GAP_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    });
    *FLOOR
}

/// Clicks sent this session, and how many of them were not physically
/// producible by a Minecraft client.
static CLICKS_SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CLICKS_UNDER_TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CLICKS_SUPPRESSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_CLICK_AT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Session click fingerprint, as `(sent, under_one_tick_apart, suppressed)`.
///
/// `under` counts clicks closer together than one 50ms client tick. A vanilla
/// client cannot produce those, so it is the honest measure of how far this
/// session's click timing sits outside what the game client can do. Counted
/// whether or not the spacing floor is enforced, so accounts that survive and
/// accounts that die can be compared on numbers instead of impressions.
pub fn click_fingerprint() -> (u64, u64, u64) {
    (
        CLICKS_SENT.load(Ordering::Relaxed),
        CLICKS_UNDER_TICK.load(Ordering::Relaxed),
        CLICKS_SUPPRESSED.load(Ordering::Relaxed),
    )
}

/// Enforce the click spacing floor and keep the session's click fingerprint.
///
/// Returns `false` when the click must not be sent. Suppressing is safe by
/// design: every caller is a poll loop or a bounded retry.
fn click_gate(window_id: u8, slot: i16) -> bool {
    let floor = click_gap_floor_ms();
    let now = mono_ms();
    let last = LAST_CLICK_AT_MS.load(Ordering::Relaxed);
    let gap = now.saturating_sub(last);

    if floor > 0 && last > 0 && gap < floor {
        let n = CLICKS_SUPPRESSED.fetch_add(1, Ordering::Relaxed) + 1;
        warn!(
            "Click spacing floor: suppressed slot {} in window {} ({}ms since the last click, floor {}ms, {} suppressed)",
            slot, window_id, gap, floor, n
        );
        return false;
    }

    // Measurement only: a vanilla client cannot emit two clicks inside one tick,
    // so this count is how often we do something it cannot.
    if last > 0 && gap < 50 {
        CLICKS_UNDER_TICK.fetch_add(1, Ordering::Relaxed);
    }

    LAST_CLICK_AT_MS.store(now, Ordering::Relaxed);
    let total = CLICKS_SENT.fetch_add(1, Ordering::Relaxed) + 1;
    if total.is_multiple_of(50) {
        info!(
            "Click fingerprint: {} sent, {} under 50ms apart, {} suppressed (floor {}ms{}), {} item hashes normalized to vanilla",
            total,
            CLICKS_UNDER_TICK.load(Ordering::Relaxed),
            CLICKS_SUPPRESSED.load(Ordering::Relaxed),
            floor,
            if floor == 0 { ", disabled" } else { "" },
            vanilla_stack::stacks_normalized()
        );
    }
    true
}

/// Send a container click packet directly to the TCP socket via
/// `with_raw_connection_mut`, bypassing the ECS command queue.
///
/// Used for time-critical slot clicks (buy button, confirm button) on the
/// auction purchase path where every millisecond matters.
///
/// The packet carries the REAL container state instead of fabricated defaults:
/// the `state_id` the server last sent us, the stack actually on the cursor, and
/// the slot change a vanilla client would have predicted. A real client applies
/// the click locally *before* sending it, so a left click on a Hypixel menu
/// button reports "that slot became empty and its item is on my cursor"; the
/// server cancels the move and resyncs, which is what a human produces. Until
/// that resync arrives the client keeps its guess, so the next click on the
/// same slot puts the item back ([`predicted_left_click`]).
/// Sending `state_id: 0` with an empty `changed_slots` map on every click of
/// every session is a packet no Minecraft client can emit.
///
/// Item hashes go through [`vanilla_stack::hashed_stack`], not azalea's
/// `HashedStack::from_item_stack`: vanilla hashes the patch after dropping
/// entries equal to the item's defaults, azalea hashes the raw wire patch.
///
/// Returns `true` when the click went out. `false` when an opt-in spacing
/// floor (`BAF_CLICK_GAP_MS`, off by default) suppressed it, or there is no
/// in-game connection.
///
/// Takes the ECS lock once for the whole click ([`write_click`]); it used to
/// take it four times, and each one waited for the running frame to finish.
fn send_raw_click(bot: &Client, window_id: u8, slot: i16) -> bool {
    let result = write_click(&mut bot.ecs.write(), bot.entity, window_id, slot);
    report_click(window_id, slot, result)
}

/// Why [`write_click`] did not send a click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickNotSent {
    /// The opt-in spacing floor suppressed it.
    Gated,
    /// The connection is not in the game protocol state.
    NotInGame,
    /// No connection, or no registries to hash the items with.
    Unavailable,
}

/// Build a vanilla-shaped left click on `slot` of `window_id` from the client
/// state in `ecs` and queue it on the connection, all under one borrow of the
/// world. Callers either hold the ECS lock ([`send_raw_click`]) or run inside
/// the frame ([`instant_buy_on_packet`]). It does not log on success, so the
/// caller can queue several clicks before paying for log output
/// ([`report_click`]).
///
/// Returns the state id echoed in the packet.
fn write_click(
    ecs: &mut bevy_ecs::world::World,
    entity: bevy_ecs::entity::Entity,
    window_id: u8,
    slot: i16,
) -> Result<u32, ClickNotSent> {
    use azalea_client::local_player::WorldHolder;
    use azalea_protocol::packets::game::s_container_click::{
        HashedStack, ServerboundContainerClick,
    };

    // Before the gate and the prediction, so a click that cannot go out
    // neither counts as sent nor moves the predicted slots.
    match ecs.get::<RawConnection>(entity) {
        None => return Err(ClickNotSent::Unavailable),
        Some(conn) if !raw_game_write_allowed(conn.state, "click") => {
            return Err(ClickNotSent::NotInGame)
        }
        Some(_) => {}
    }

    if !click_gate(window_id, slot) {
        return Err(ClickNotSent::Gated);
    }

    let prediction = if *LEGACY_CLICK_SHAPE {
        None
    } else {
        predicted_left_click(ecs, entity, window_id, slot)
    };
    // Echoed into the packet and logged, so a stale azalea-tracked state_id is
    // visible in the log instead of being an invisible assumption.
    let echoed_state_id = prediction.as_ref().map_or(0, |p| p.state_id);

    let packet = match prediction {
        None => ServerboundContainerClick {
            container_id: window_id as i32,
            state_id: 0,
            slot_num: slot,
            button_num: 0,
            click_type: ClickType::Pickup,
            changed_slots: Default::default(),
            carried_item: HashedStack(None),
        },
        Some(click) => {
            let Some(world_holder) = ecs.get::<WorldHolder>(entity) else {
                error!("Cannot build click without the active registry holder");
                return Err(ClickNotSent::Unavailable);
            };
            let world = world_holder.shared.read();
            let reg = &world.registries;
            ServerboundContainerClick {
                container_id: window_id as i32,
                state_id: click.state_id,
                slot_num: slot,
                button_num: 0,
                click_type: ClickType::Pickup,
                changed_slots: click
                    .changed_slots
                    .iter()
                    .map(|(index, item)| (*index, vanilla_stack::hashed_stack(item, reg)))
                    .collect(),
                carried_item: vanilla_stack::hashed_stack(&click.carried, reg),
            }
        }
    };

    let Some(mut conn) = ecs.get_mut::<RawConnection>(entity) else {
        return Err(ClickNotSent::Unavailable);
    };
    if let Err(e) = conn.write(packet) {
        error!(
            "raw click write failed (window {} slot {}): {e}",
            window_id, slot
        );
    }
    Ok(echoed_state_id)
}

/// Log the outcome of a [`write_click`]; `true` when the click went out.
fn report_click(window_id: u8, slot: i16, result: Result<u32, ClickNotSent>) -> bool {
    match result {
        Ok(state_id) => {
            // If azalea's tracked state_id is itself always 0, the echo is
            // cosmetic and the desync signal lives somewhere else.
            info!(
                "Raw-clicked slot {} in window {} (state_id {})",
                slot, window_id, state_id
            );
            true
        }
        // click_gate already logged it.
        Err(ClickNotSent::Gated) => false,
        Err(ClickNotSent::NotInGame) => {
            warn!(
                "Not clicking slot {} in window {}: the connection left game state",
                slot, window_id
            );
            false
        }
        Err(ClickNotSent::Unavailable) => {
            error!(
                "Cannot send raw click on slot {} in window {} without an active connection",
                slot, window_id
            );
            false
        }
    }
}

// ═══════════════════════════ Drill part-out ═══════════════════════════
// Config-gated (`remove_drill_parts`, off by default) workflow that pulls the
// installed parts out of a just-bought drill via Jotraeline Greatforge (Abiphone)
// so the parts + stripped drill sell separately. Deliberately slow and defensive:
// waits for every GUI to load, opens no other menus, and bails cleanly (closing
// any open window) the instant anything is unexpected. Listing afterwards is left
// to the normal periodic finder inventory upload.

/// Set once from config at startup; read by the purchase handler in the event loop.
pub static REMOVE_DRILL_PARTS: AtomicBool = AtomicBool::new(false);
/// Single-flight guard so two part-outs never overlap.
static DRILL_WORKFLOW_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Enable/disable the drill part-out workflow (called from `main` with the config value).
pub fn set_remove_drill_parts(enabled: bool) {
    REMOVE_DRILL_PARTS.store(enabled, Ordering::Relaxed);
}

/// Anvil ("Drill Anvil") slot map, confirmed from the SlotLogger trace: the drill
/// goes into slot 29; the three left-column buttons remove Fuel Tank / Drill
/// Engine / Upgrade Module (clicking one with no part attached is a harmless
/// "does not have a … attached" chat message, so it is always safe to click all).
const DRILL_ANVIL_INPUT_SLOT: i16 = 29;
const DRILL_REMOVE_SLOTS: [i16; 3] = [9, 18, 27];

/// True for each Hypixel drill-part slot that currently has a part installed.
/// `ExtraAttributes` stores an installed part under `drill_part_fuel_tank` /
/// `drill_part_engine` / `drill_part_upgrade_module`.
fn drill_parts_installed(item_data: &azalea_inventory::ItemStackData) -> [bool; 3] {
    use azalea_inventory::components::CustomData;
    let Some(custom_data) = item_data.component_patch.get::<CustomData>() else {
        return [false; 3];
    };
    let Ok(nbt_val) = serde_json::to_value(&custom_data.nbt) else {
        return [false; 3];
    };
    let ea = nbt_val.get("ExtraAttributes");
    let has = |k: &str| ea.and_then(|e| e.get(k)).is_some();
    [
        has("drill_part_fuel_tank"),
        has("drill_part_engine"),
        has("drill_part_upgrade_module"),
    ]
}

/// Locate a drill WITH at least one removable part in the player inventory.
/// Returns the player-range-relative index and the item's display name.
fn find_drill_with_parts(bot: &Client) -> Option<(usize, String)> {
    let menu = bot.menu().expect("client inventory unavailable");
    let slots = menu.slots();
    let range = menu.player_slots_range();
    for (i, item) in slots[range.clone()].iter().enumerate() {
        if let azalea_inventory::ItemStack::Present(data) = item {
            let name = get_item_display_name_from_slot(item).unwrap_or_default();
            if name.to_lowercase().contains("drill")
                && drill_parts_installed(data).iter().any(|&p| p)
            {
                return Some((i, name));
            }
        }
    }
    None
}

/// First player-inventory item whose (lowercased) name matches `pred`.
/// Returns the player-range-relative index and the display name.
fn find_in_player_inv<F: Fn(&str) -> bool>(bot: &Client, pred: F) -> Option<(usize, String)> {
    let menu = bot.menu().expect("client inventory unavailable");
    let slots = menu.slots();
    let range = menu.player_slots_range();
    for (i, item) in slots[range.clone()].iter().enumerate() {
        let name = get_item_display_name_from_slot(item).unwrap_or_default();
        if !name.is_empty() && pred(&name.to_lowercase()) {
            return Some((i, name));
        }
    }
    None
}

/// First slot in the currently open window whose name contains `needle`.
fn find_window_slot_named(bot: &Client, needle: &str) -> Option<i16> {
    let menu = bot.menu().expect("client inventory unavailable");
    let slots = menu.slots();
    let needle = needle.to_lowercase();
    for (i, item) in slots.iter().enumerate() {
        let name = get_item_display_name_from_slot(item).unwrap_or_default();
        if !name.is_empty() && name.to_lowercase().contains(&needle) {
            return Some(i as i16);
        }
    }
    None
}

/// Poll until a slot named `needle` appears in the open window, or `timeout`.
async fn wait_for_slot_named(
    bot: &Client,
    needle: &str,
    timeout: std::time::Duration,
) -> Option<i16> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(slot) = find_window_slot_named(bot, needle) {
            return Some(slot);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// Poll until the current window's title matches `pred`, or `timeout`. Returns the window id.
async fn wait_for_window<F: Fn(&str) -> bool>(
    state: &BotClientState,
    timeout: std::time::Duration,
    pred: F,
) -> Option<u8> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let (Some(id), Some(title)) = (
            state.handlers.current_window_id(),
            state.handlers.current_window_title(),
        ) {
            if pred(&title) {
                return Some(id);
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
}

/// Shift-click (QUICK_MOVE) a slot, moves its whole stack to the other grid.
fn send_raw_shift_click(bot: &Client, window_id: u8, slot: i16) {
    use azalea_protocol::packets::game::s_container_click::{
        HashedStack, ServerboundContainerClick,
    };
    if !click_gate(window_id, slot) {
        return;
    }
    let predicted = if *LEGACY_CLICK_SHAPE {
        None
    } else {
        predicted_shift_click(bot, window_id, slot)
    };
    if let Some(click) = predicted {
        // vanilla runs quickMoveStack on its own menu first, so the packet
        // names the source slot and every destination slot it filled
        let packet = match bot.with_registry_holder(|reg| ServerboundContainerClick {
            container_id: window_id as i32,
            state_id: click.state_id,
            slot_num: slot,
            button_num: 0,
            click_type: ClickType::QuickMove,
            changed_slots: click
                .changed_slots
                .iter()
                .map(|(index, item)| (*index, vanilla_stack::hashed_stack(item, reg)))
                .collect(),
            carried_item: vanilla_stack::hashed_stack(&click.carried, reg),
        }) {
            Ok(packet) => packet,
            Err(error) => {
                error!("Cannot build shift-click without the active registry holder: {error}");
                return;
            }
        };
        write_raw_shift_click(bot, window_id, slot, packet);
        return;
    }
    let snapshot = if *LEGACY_CLICK_SHAPE {
        None
    } else {
        live_container_state(bot, slot)
    };
    let packet = match snapshot {
        None => ServerboundContainerClick {
            container_id: window_id as i32,
            state_id: 0,
            slot_num: slot,
            button_num: 0,
            click_type: ClickType::QuickMove,
            changed_slots: Default::default(),
            carried_item: HashedStack(None),
        },
        Some((state_id, carried, clicked)) => match bot.with_registry_holder(|reg| {
            use azalea_inventory::ItemStack;
            // QUICK_MOVE empties the source slot; the destination is chosen by
            // the server-side menu, so only the source is claimed here.
            let moved = clicked.is_present();
            ServerboundContainerClick {
                container_id: window_id as i32,
                state_id,
                slot_num: slot,
                button_num: 0,
                click_type: ClickType::QuickMove,
                changed_slots: if moved {
                    [(
                        slot as u16,
                        vanilla_stack::hashed_stack(&ItemStack::Empty, reg),
                    )]
                    .into_iter()
                    .collect()
                } else {
                    Default::default()
                },
                carried_item: vanilla_stack::hashed_stack(&carried, reg),
            }
        }) {
            Ok(packet) => packet,
            Err(error) => {
                error!("Cannot build shift-click without the active registry holder: {error}");
                return;
            }
        },
    };
    write_raw_shift_click(bot, window_id, slot, packet);
}

/// A shift-click on the open menu predicted like vanilla's
/// `handleContainerInput`: `quickMoveStack` on what the client shows, so
/// `changed_slots` holds the emptied source and the filled destinations.
/// `None` when azalea does not have `window_id` open.
fn predicted_shift_click(
    bot: &Client,
    window_id: u8,
    slot: i16,
) -> Option<azalea_client::inventory::PredictedClick> {
    use azalea::entity::inventory::Inventory;
    use azalea_client::inventory::{predict_click, ClickPrediction, PredictedClick};
    use azalea_inventory::operations::{ClickOperation, QuickMoveClick};

    bot.query_self::<(&Inventory, Option<&mut ClickPrediction>), _>(|(inventory, prediction)| {
        let mut prediction = prediction?;
        if inventory.id != window_id as i32 {
            return None;
        }
        let view = prediction.view(inventory);
        if !super::vanilla_menu::is_chest_menu(view.menu()) {
            return Some(predict_click(
                inventory,
                &mut prediction,
                &ClickOperation::QuickMove(QuickMoveClick::Left { slot: slot as u16 }),
                &Default::default(),
            ));
        }
        // azalea fills the player inventory in the wrong order for a chest,
        // see vanilla_menu
        let before = view.menu().slots();
        let container_slots = *view.menu().player_slots_range().start();
        let mut after = before.clone();
        super::vanilla_menu::chest_shift_click(&mut after, container_slots, slot as usize);
        let mut changed_slots = Vec::new();
        for (index, (old, new)) in before.iter().zip(after.iter()).enumerate() {
            if old != new {
                changed_slots.push((index as u16, new.clone()));
                prediction.slots.insert(index as u16, new.clone());
            }
        }
        prediction.carried = Some(view.carried.clone());
        Some(PredictedClick {
            state_id: inventory.state_id,
            changed_slots,
            carried: view.carried,
        })
    })
    .ok()
    .flatten()
}

fn write_raw_shift_click(
    bot: &Client,
    window_id: u8,
    slot: i16,
    packet: azalea_protocol::packets::game::s_container_click::ServerboundContainerClick,
) {
    let in_game = std::cell::Cell::new(true);
    if let Err(error) = bot.with_raw_connection_mut(|mut raw_conn| {
        if !raw_game_write_allowed(raw_conn.state, "shift-click") {
            in_game.set(false);
            return;
        }
        if let Err(e) = raw_conn.write(packet) {
            error!(
                "raw shift-click write failed (window {} slot {}): {e}",
                window_id, slot
            );
        }
    }) {
        error!("Cannot send raw shift-click without an active connection: {error}");
        return;
    }
    if !in_game.get() {
        warn!(
            "Not shift-clicking slot {} in window {}: the connection left game state",
            slot, window_id
        );
        return;
    }
    info!("Raw shift-clicked slot {} in window {}", slot, window_id);
}

/// The id of the menu azalea has open: 0 when only the player's inventory is
/// up, `None` outside game state (no inventory then).
fn open_menu_id(bot: &Client) -> Option<i32> {
    bot.component::<azalea::entity::inventory::Inventory>()
        .ok()
        .map(|inventory| inventory.id)
}

/// The cursor a vanilla client would show: azalea's pending click guess, or
/// the server's cursor when there is none.
fn predicted_cursor_empty(bot: &Client) -> bool {
    use azalea::entity::inventory::Inventory;
    use azalea_client::inventory::ClickPrediction;

    bot.query_self::<(&Inventory, Option<&ClickPrediction>), _>(|(inventory, prediction)| {
        let carried = prediction
            .and_then(|p| p.carried.clone())
            .unwrap_or_else(|| inventory.carried.clone());
        !carried.is_present()
    })
    .unwrap_or(true)
}

/// Write `container_close(window_id)` straight to the socket, in game state
/// only. Returns whether it went out.
fn write_container_close(bot: &Client, window_id: u8) -> bool {
    let sent = std::cell::Cell::new(false);
    if let Err(error) = bot.with_raw_connection_mut(|mut raw_conn| {
        if !raw_game_write_allowed(raw_conn.state, "container close") {
            return;
        }
        match raw_conn.write(ServerboundContainerClose {
            container_id: window_id as i32,
        }) {
            Ok(()) => sent.set(true),
            Err(e) => error!(
                "raw container close write failed (window {}): {e}",
                window_id
            ),
        }
    }) {
        error!("Cannot send raw container close without an active connection: {error}");
    }
    sent.get()
}

/// Vanilla's `closeContainer` sends the close and then runs
/// `clientSideCloseContainer`: the open menu becomes the inventory menu again,
/// with an empty cursor and no click guesses. azalea never sees a raw close,
/// so without this `bot.menu()` kept returning the closed chest, and every
/// window-0 click computed from it used the chest's slot numbers.
///
/// Only when azalea still has exactly `window_id` open: a newer menu the
/// server opened meanwhile is not ours to close.
fn apply_clientside_close(bot: &Client, window_id: u8) {
    use azalea::entity::inventory::Inventory;
    use azalea_client::inventory::ClientsideCloseContainerEvent;

    let mut ecs = bot.ecs.write();
    let still_open = ecs
        .get::<Inventory>(bot.entity)
        .is_some_and(|inventory| inventory.id == window_id as i32 && inventory.id != 0);
    if still_open {
        ecs.trigger(ClientsideCloseContainerEvent { entity: bot.entity });
    }
}

/// Close whatever container is open, so what follows happens with only the
/// player's inventory up. A vanilla client has one screen at a time: it
/// cannot click its own inventory, pick a hotbar slot or right-click an item
/// while a chest screen is open. Returns false when one is still open.
async fn close_open_container(bot: &Client, handlers: &BotEventHandlers) -> bool {
    let Some(id) = open_menu_id(bot) else {
        return false;
    };
    if id == 0 {
        return true;
    }
    let id = id as u8;
    if handlers.current_window_id() == Some(id) {
        send_raw_close(bot, id, handlers);
    } else if write_container_close(bot, id) {
        // azalea holds a container our tracking forgot; vanilla's screen
        // would still be up, so it is closed the same way
        apply_clientside_close(bot, id);
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    open_menu_id(bot) == Some(0)
}

/// Bring the main-inventory stack at `rel_idx` (0-26) to hotbar slot 0 the
/// way a player does it: open the inventory (client-side, no packet), pick
/// the stack up, put it on hotbar slot 0, put whatever was there back where
/// the stack came from, and close the inventory, which sends
/// `container_close(0)`.
///
/// The old two-click move left the swapped-out stack on the cursor, never
/// closed window 0, and ran while the shop window was still open.
async fn move_to_first_hotbar_slot(
    bot: &Client,
    state: &BotClientState,
    rel_idx: usize,
) -> std::result::Result<(), String> {
    let main_start = bot
        .menu()
        .map(|menu| *menu.player_slots_range().start())
        .map_err(|_| "no inventory (not in game)".to_string())?;
    let source = (main_start + rel_idx) as i16;
    // window 0 numbering: hotbar slot 0 is menu slot 36
    let hotbar_first: i16 = 36;

    for (n, slot) in [source, hotbar_first, source].into_iter().enumerate() {
        // the third click only puts back what hotbar slot 0 held
        if n == 2 && predicted_cursor_empty(bot) {
            break;
        }
        if open_menu_id(bot) != Some(0) {
            return Err("a container opened while moving the item".to_string());
        }
        click_window_slot(bot, &state.last_window_id, 0, slot).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    if !predicted_cursor_empty(bot) {
        warn!("[UseItem] Cursor still holds a stack after the move; closing returns it");
    }
    write_container_close(bot, 0);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    Ok(())
}

/// Right-click the item in player slot `rel_idx` (0-26 main inventory, 27-35
/// hotbar) the way vanilla does.
///
/// Pressing a hotbar key only changes the selected slot; the next tick's
/// `ensureHasSentCarriedItem` sends `set_carried_item` if, and only if, it
/// changed. `startUseItem` then sends `use_item` with the next
/// block-prediction sequence and the player's real rotation. The raw packets
/// this replaced sent `set_carried_item` even when nothing changed, and
/// `use_item` with sequence 0 (vanilla starts at 1) and rotation 0/0, which
/// the server applies, snapping the head to 0/0 on every use.
async fn use_inventory_item(
    bot: &Client,
    state: &BotClientState,
    rel_idx: usize,
) -> std::result::Result<(), String> {
    if !close_open_container(bot, &state.handlers).await {
        return Err("a container is still open".to_string());
    }
    let hotbar_slot = if rel_idx >= 27 {
        (rel_idx - 27) as u8
    } else {
        move_to_first_hotbar_slot(bot, state, rel_idx).await?;
        0
    };
    if hotbar_slot > 8 || connection_state(bot) != Some(ConnectionProtocol::Game) {
        return Err("not in game".to_string());
    }
    bot.set_selected_hotbar_slot(hotbar_slot);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    if connection_state(bot) != Some(ConnectionProtocol::Game) || open_menu_id(bot) != Some(0) {
        return Err("left game or a container opened before the right-click".to_string());
    }
    if let Ok(hit) = bot.hit_result() {
        if !hit.miss() {
            // vanilla sends use_item_on / interact for what the crosshair is
            // on; azalea does the same
            debug!("[UseItem] Crosshair is on a block or entity, not air");
        }
    }
    bot.start_use_item();
    Ok(())
}

/// Entry point spawned from the purchase handler. Confirms the buy is a drill with
/// parts, marks the bot busy, runs the strip, then always restores state + closes
/// any window it left open.
async fn remove_drill_parts_workflow(bot: Client, state: BotClientState, purchased_name: String) {
    if DRILL_WORKFLOW_ACTIVE.swap(true, Ordering::AcqRel) {
        debug!(
            "[DrillParts] Already running, skipping '{}'",
            purchased_name
        );
        return;
    }
    struct ActiveGuard;
    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            DRILL_WORKFLOW_ACTIVE.store(false, Ordering::Release);
        }
    }
    let _active = ActiveGuard;

    // Let the buy settle into the inventory before inspecting it.
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;

    // Only act on a drill that actually has removable parts.
    let Some((_rel_idx, drill_name)) = find_drill_with_parts(&bot) else {
        debug!(
            "[DrillParts] '{}' has no removable parts, nothing to do",
            purchased_name
        );
        return;
    };
    info!(
        "[DrillParts] '{}' has parts, starting part-out (intentionally slow)",
        drill_name
    );

    // Mark busy so the listing path doesn't grab the assembled drill mid-strip.
    let prev_state = *state.bot_state.read();
    *state.bot_state.write() = BotState::Purchasing;

    let result = drill_parts_inner(&bot, &state, &drill_name).await;

    // Always clean up: close any window we left open, then restore the prior state.
    if let Some(wid) = state.handlers.current_window_id() {
        send_raw_close(&bot, wid, &state.handlers);
    }
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    *state.bot_state.write() = prev_state;

    match result {
        Ok(()) => info!(
            "[DrillParts] '{}' parted out; parts + stripped drill re-list on the next inventory upload",
            drill_name
        ),
        Err(e) => warn!("[DrillParts] '{}' aborted safely: {}", drill_name, e),
    }
}

/// The sequential GUI steps. Returns Err (triggering cleanup) on anything unexpected.
async fn drill_parts_inner(
    bot: &Client,
    state: &BotClientState,
    drill_name: &str,
) -> std::result::Result<(), String> {
    // Start clean: close any stray window and let it settle.
    if let Some(wid) = state.handlers.current_window_id() {
        send_raw_close(bot, wid, &state.handlers);
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    }

    // 1. Abiphone → hotbar → right-click to open the contacts screen.
    let (abi_idx, abi_name) = find_in_player_inv(bot, |n| n.contains("abiphone"))
        .ok_or_else(|| "no abiphone in inventory".to_string())?;
    info!("[DrillParts] Opening {}", abi_name);
    use_inventory_item(bot, state, abi_idx).await?;

    // 2. Wait for the contacts screen and find Jotraeline Greatforge by name.
    let jot_slot = wait_for_slot_named(
        bot,
        "jotraeline greatforge",
        std::time::Duration::from_secs(6),
    )
    .await
    .ok_or_else(|| "Abiphone contacts did not show Jotraeline Greatforge".to_string())?;
    let contacts_wid = state
        .handlers
        .current_window_id()
        .ok_or_else(|| "contacts window closed unexpectedly".to_string())?;
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    info!(
        "[DrillParts] Calling Jotraeline Greatforge (slot {})",
        jot_slot
    );
    click_window_slot(bot, &state.last_window_id, contacts_wid, jot_slot).await;

    // 3. Wait for the call to connect and the Drill Anvil to open (it rings a few seconds).
    let anvil_wid = wait_for_window(state, std::time::Duration::from_secs(12), |t| {
        t.to_lowercase().contains("drill anvil")
    })
    .await
    .ok_or_else(|| "Drill Anvil did not open".to_string())?;
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await; // let slot data load

    // 4. Put the drill into the anvil's input slot (29).
    let drill_slot = find_window_slot_named(bot, drill_name)
        .ok_or_else(|| "drill not visible in the anvil window".to_string())?;
    info!(
        "[DrillParts] Inserting drill from slot {} into input {}",
        drill_slot, DRILL_ANVIL_INPUT_SLOT
    );
    click_window_slot(bot, &state.last_window_id, anvil_wid, drill_slot).await; // pick up
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    click_window_slot(
        bot,
        &state.last_window_id,
        anvil_wid,
        DRILL_ANVIL_INPUT_SLOT,
    )
    .await; // place
    tokio::time::sleep(std::time::Duration::from_millis(1300)).await; // let the buttons populate

    // 5. Remove each part (harmless chat error if a part isn't present).
    for slot in DRILL_REMOVE_SLOTS {
        click_window_slot(bot, &state.last_window_id, anvil_wid, slot).await;
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;

    // 6. Take the stripped drill back out (shift-click the input slot).
    send_raw_shift_click(bot, anvil_wid, DRILL_ANVIL_INPUT_SLOT);
    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;

    Ok(())
}

/// Send a container close packet directly to the TCP socket via
/// `with_raw_connection_mut`, bypassing the ECS command queue.
///
/// The ECS trigger pipeline (`write_packet`) can silently fail to deliver
/// `ServerboundContainerClose` when the schedule is busy, leaving windows
/// stuck open indefinitely.  Writing directly to TCP guarantees the close
/// packet reaches the server immediately, matching the reliability of
/// `send_raw_click` and `send_raw_chat_command`.
///
/// Also eagerly clears the local window tracking state (`current_window_id`,
/// `current_window_title`, `current_window_type`) so that subsequent code
/// never sees a stale window ID.  Hypixel does not always respond with a
/// `ClientboundContainerClose` packet, so relying on the server response to
/// clear client-side state left windows "stuck open" and forced SafeClose to
/// fire on the next command.  Clearing eagerly is harmless: if the server
/// does send `ClientboundContainerClose`, the `ContainerClose` handler
/// re-clears the already-`None` fields.
/// Send a ContainerClose, but ONLY if we still believe that exact window is
/// open.
///
/// A vanilla client only emits ServerboundContainerClose when its own GUI is
/// closed by input on a window it knows is open.  When the server has already
/// torn the container down (e.g. a successful purchase: the server closes the
/// Confirm Purchase window and re-renders the auction view), a close for that
/// id is a packet no real client produces — and this path fired it on every
/// single buy.  Same class of "impossible action" as the stale click from
/// #01E34397, one packet category up.
fn send_raw_close(bot: &Client, window_id: u8, handlers: &BotEventHandlers) {
    // Claim the close and clear the tracking atomically before writing. The
    // old check-then-clear left a gap: on 2026-12-14 16:21:18.679/.680 the
    // Slot-31 non-purchasable handler and SafeClose both passed the guard
    // 1.1 ms apart and wrote two ContainerClose packets for window 54. Only
    // the caller that actually removes the tracked window may send the packet;
    // a caller for a different id leaves that open window tracked.
    if !handlers.claim_window_close(window_id) {
        debug!(
            "Not closing window {} (currently tracked open window: {:?}) — \
             server-side close/rebuild already unwound it",
            window_id,
            handlers.current_window_id()
        );
        return;
    }
    if write_container_close(bot, window_id) {
        apply_clientside_close(bot, window_id);
    }
    debug!("Raw-closed window {}", window_id);
}

/// After clicking a Cancel button in a bazaar order management window, wait for
/// confirmation that the server processed the cancellation.  Returns `true` when
/// the Cancel button disappears from the window (or the window itself changes),
/// `false` on timeout (meaning the cancel click was likely not processed).
async fn wait_for_cancel_confirmation(
    bot: &Client,
    last_window_id: &Arc<RwLock<u8>>,
    window_id: u8,
) -> bool {
    let deadline = tokio::time::Instant::now()
        + tokio::time::Duration::from_secs(ORDER_ACTION_CONFIRMATION_TIMEOUT_SECS);
    loop {
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        // Window changed — server processed the action
        if *last_window_id.read() != window_id {
            return true;
        }
        // Cancel button gone — cancellation confirmed
        let slots = bot.menu().expect("client inventory unavailable").slots();
        if find_slot_by_name(&slots, "Cancel").is_none() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
    }
}

/// After clicking a Collect button in a bazaar order management window, wait for
/// confirmation that the server processed the collection.  Returns `true` when
/// the Collect button disappears from the window (or the window itself changes),
/// `false` on timeout (meaning the collect click was likely not processed).
async fn wait_for_collect_confirmation(
    bot: &Client,
    last_window_id: &Arc<RwLock<u8>>,
    window_id: u8,
) -> bool {
    let deadline = tokio::time::Instant::now()
        + tokio::time::Duration::from_secs(ORDER_ACTION_CONFIRMATION_TIMEOUT_SECS);
    loop {
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        // Window changed — server processed the action
        if *last_window_id.read() != window_id {
            return true;
        }
        // Collect button gone — collection confirmed
        let slots = bot.menu().expect("client inventory unavailable").slots();
        if find_slot_by_name(&slots, "Collect").is_none()
            && find_slot_by_name(&slots, "Claim").is_none()
        {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
    }
}

/// Check the internal ManageOrders deadline.  If exceeded, close the current window
/// and return the bot to Idle so the command queue isn't blocked for the full 60-second
/// external timeout.  Returns `true` when the deadline was hit (caller should `return`).
fn check_manage_orders_deadline(bot: &Client, state: &BotClientState, window_id: u8) -> bool {
    if let Some(deadline) = *state.manage_orders_deadline.read() {
        if tokio::time::Instant::now() >= deadline {
            warn!("[ManageOrders] Internal deadline exceeded — closing window and going Idle");
            send_raw_close(bot, window_id, &state.handlers);
            *state.manage_orders_deadline.write() = None;
            // Clear the order-limit flag so new flips aren't blocked after timeout.
            state.bazaar_at_limit.store(false, Ordering::Relaxed);
            *state.bot_state.write() = BotState::Idle;
            return true;
        }
    }
    // Also abort if AH flips are incoming — ManageOrders would block the
    // AH purchase flow.  The order will be re-queued after the AH pause.
    if state.bazaar_flips_paused.load(Ordering::Relaxed) {
        info!("[ManageOrders] AH flips incoming — aborting ManageOrders to free queue");
        send_raw_close(bot, window_id, &state.handlers);
        *state.manage_orders_deadline.write() = None;
        state.bazaar_at_limit.store(false, Ordering::Relaxed);
        *state.bot_state.write() = BotState::Idle;
        return true;
    }
    false
}

/// Close the current window and re-navigate to /bz so the ManagingOrders flow
/// can continue from a clean state.  A delay between the close and the
/// chat command gives the server time to process the ContainerClose before the
/// new /bz command arrives, and avoids "Sending packets too fast!" kicks.
/// Raised from 500 → 800 ms to reduce kick frequency under heavy GUI cycling.
async fn close_window_and_reopen_bz(bot: &Client, state: &BotClientState, window_id: u8) {
    if *state.last_window_id.read() == window_id {
        send_raw_close(bot, window_id, &state.handlers);
        tokio::time::sleep(tokio::time::Duration::from_millis(800)).await;
        send_chat_command(bot, "/bz");
    }
}

/// True when the slot's stack size differs from the count the listing price
/// was computed for, i.e. listing the slot as-is would sell the wrong quantity
/// for `starting_bid`.
///
/// The finder prices the WHOLE held stack (key `ID x{count}`, `listAt` is the
/// price of all N) and tells us N, so a 32x slot priced for 32 lists as-is.
/// COFL `createAuction` and manual listings price ONE item (priced_count 1):
/// listing a count-N slot at that price sells N copies for the price of one
/// (user report: two drills sold for a single drill's price, -60M).
fn stack_price_mismatch(slot_count: i32, priced_count: u32) -> bool {
    slot_count.max(1) as u32 != priced_count.max(1)
}

/// Refuse to list a slot whose stack size does not match the priced count
/// (see `stack_price_mismatch`): warn, emit an event for the chat/panel layer,
/// close the window and go idle. The item stays in the inventory.
fn refuse_stacked_listing(
    bot: &Client,
    state: &BotClientState,
    window_id: u8,
    item_name: &str,
    count: u32,
) {
    let priced_count = (*state.auction_priced_count.read()).max(1);
    warn!(
        "[Auction] Refusing to list \"{}\" — slot holds {}x but the listing price is for {}x",
        item_name, count, priced_count
    );
    let _ = state.event_tx.send(BotEvent::AuctionRefusedStacked {
        item_name: item_name.to_string(),
        count,
        priced_count,
    });
    send_raw_close(bot, window_id, &state.handlers);
    *state.bot_state.write() = BotState::Idle;
}

/// If the auction item preview slot (slot 13) in "Create BIN Auction" is already
/// occupied by a real item (e.g. from a previously failed auction creation or a
/// purchased item auto-placed by the server), click it to return the stuck item
/// to inventory so our item can be placed without triggering "You already have an
/// item in the auction slot!".
///
/// Glass panes and other GUI filler/decoration items are ignored — Hypixel uses
/// them as placeholder visuals and clicking them is a no-op that wastes time.
async fn clear_auction_preview_slot(
    bot: &Client,
    state: &BotClientState,
    window_id: u8,
    slots: &[azalea_inventory::ItemStack],
) {
    if slots.len() > 13 && !slots[13].is_empty() {
        let kind = slots[13].kind().to_string().to_lowercase();
        if kind.contains("glass_pane") || kind.contains("barrier") || kind.contains("stone_button")
        {
            debug!(
                "[Auction] Slot 13 is GUI filler ({}) — not a stuck item, skipping",
                kind
            );
            return;
        }
        warn!("[Auction] Slot 13 already occupied ({}) — clicking to clear stuck item before placing ours", kind);
        click_window_slot(bot, &state.last_window_id, window_id, 13).await;
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    }
}

/// Shared startup workflow: cancel old orders, claim sold items, then emit StartupComplete.
/// Called from both the chat-based detection path and the 30-second watchdog.
/// Matches TypeScript BAF.ts `runStartupWorkflow` all 4 steps.
///
/// Commands are enqueued through the shared CommandQueue so they go through
/// `execute_command`, which handles all required initialisation (deadlines,
/// processed-set clearing, SafeClose of stale windows, etc.).
#[allow(clippy::too_many_arguments)]
async fn run_startup_workflow(
    _bot: Client,
    bot_state: Arc<RwLock<BotState>>,
    event_tx: tokio::sync::mpsc::UnboundedSender<BotEvent>,
    manage_orders_cancelled: Arc<RwLock<u64>>,
    auto_cookie_hours: Arc<RwLock<u64>>,
    command_queue: Arc<RwLock<Option<CommandQueue>>>,
    startup_in_progress: Arc<AtomicBool>,
    enable_bazaar_flips: Arc<AtomicBool>,
) {
    use crate::types::{CommandPriority, CommandType};

    // Prevent duplicate startup runs.
    if startup_in_progress.swap(true, Ordering::SeqCst) {
        debug!("[Startup] Workflow already running, skipping duplicate start");
        return;
    }

    // Do not run startup steps while another interactive flow is active.
    // Wait briefly for idle/grace period; abort if the bot stays busy.
    let entry_deadline =
        tokio::time::Instant::now() + tokio::time::Duration::from_secs(STARTUP_ENTRY_TIMEOUT_SECS);
    loop {
        let current_state = *bot_state.read();
        if matches!(current_state, BotState::GracePeriod | BotState::Idle) {
            break;
        }
        if tokio::time::Instant::now() >= entry_deadline {
            warn!(
                "[Startup] Skipping startup workflow: bot stayed busy in state {:?}",
                current_state
            );
            startup_in_progress.store(false, Ordering::Relaxed);
            return;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
    }

    // Grab a clone of the command queue. If none is set (unit tests / standalone),
    // falling back to the legacy direct-drive approach would be complex, so we just
    // skip — the queue is always set in production via main.rs.
    let queue = {
        let guard = command_queue.read();
        match guard.as_ref() {
            Some(q) => q.clone(),
            None => {
                warn!("[Startup] No command queue available — skipping queue-based startup");
                startup_in_progress.store(false, Ordering::Relaxed);
                return;
            }
        }
    };

    info!("╔══════════════════════════════════════╗");
    info!("║        BAF Startup Workflow          ║");
    info!("╚══════════════════════════════════════╝");

    // Helper: enqueue a command and wait until the queue processor completes it.
    // Returns true if the command completed, false on timeout.
    async fn await_queued_command(
        queue: &CommandQueue,
        _bot_state: &Arc<RwLock<BotState>>,
        cmd_type: CommandType,
        timeout_secs: u64,
    ) -> bool {
        let cmd_id = queue.enqueue(cmd_type, CommandPriority::Critical, false);
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(timeout_secs);
        loop {
            tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
            // Command has been fully processed by the queue processor
            if !queue.contains_command_id(&cmd_id) {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                warn!("[Startup] Timed out waiting for command {:?}", cmd_id);
                return false;
            }
        }
    }

    // Step 1/4: Cookie check
    let cookie_hours = *auto_cookie_hours.read();
    if cookie_hours > 0 {
        info!("[Startup] Step 1/4: Checking cookie status...");
        let _ = event_tx.send(BotEvent::ChatMessage(
            "§f[§4BAF§f]: §7[Startup] §bStep 1/4: §fChecking cookie status...".to_string(),
        ));
        await_queued_command(&queue, &bot_state, CommandType::CheckCookie, 60).await;
        info!("[Startup] Step 1/4: Cookie check complete");
        let _ = event_tx.send(BotEvent::ChatMessage(
            "§f[§4BAF§f]: §a[Startup] Cookie check complete".to_string(),
        ));
        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    } else {
        info!("[Startup] Step 1/4: Cookie check skipped (AUTO_COOKIE=0)");
    }

    // Step 2/4: Bazaar order management.
    //
    // Skipped ENTIRELY when bazaar flips are disabled.  Not just the destructive
    // "clean slate" cancel — the collect-only pass is skipped too.  A user who
    // turned the bazaar finder off is using those orders themselves (co-op
    // buy/sell orders, other macros), and having the bot claim filled orders out
    // from under them fills the inventory and stops AH flips.  With bazaar flips
    // off the bot never touches the orders window on its own; only explicit
    // user actions (web panel buttons) still manage orders.
    let orders_cancelled = if enable_bazaar_flips.load(Ordering::Relaxed) {
        info!("[Startup] Step 2/4: Managing bazaar orders (startup: cancel + collect)...");
        await_queued_command(
            &queue,
            &bot_state,
            CommandType::ManageOrders {
                cancel_open: true,
                target_item: None,
            },
            50,
        )
        .await;
        let cancelled = *manage_orders_cancelled.read();
        info!(
            "[Startup] Step 2/4: Order management complete — {} order(s) cancelled",
            cancelled
        );
        cancelled
    } else {
        info!("[Startup] Step 2/4: Skipped — bazaar flips disabled (no cancel, no claim)");
        0
    };

    // Step 3/4: Claim sold items
    info!("[Startup] Step 3/4: Claiming sold items...");
    await_queued_command(&queue, &bot_state, CommandType::ClaimSoldItem, 60).await;

    // Step 3b/4: Claim purchased items
    info!("[Startup] Step 3b/4: Claiming purchased items (Your Bids)...");
    await_queued_command(&queue, &bot_state, CommandType::ClaimPurchasedItem, 60).await;

    // Ensure Idle before emitting completion
    *bot_state.write() = BotState::Idle;

    // Step 4/4: Emit StartupComplete — main.rs requests bazaar flips and sends webhook
    info!("[Startup] Step 4/4: Startup complete - bot is ready to flip!");
    startup_in_progress.store(false, Ordering::Relaxed);
    let _ = event_tx.send(BotEvent::StartupComplete { orders_cancelled });
}

/// Parse "You purchased <item> for <price> coins!" → (item_name, price)
fn parse_purchased_message(msg: &str) -> Option<(String, u64)> {
    // "You purchased <item> for <price> coins!"
    let after = msg.strip_prefix("You purchased ")?;
    let for_idx = after.rfind(" for ")?;
    let item_name = after[..for_idx].to_string();
    let rest = &after[for_idx + 5..];
    let coins_idx = rest.find(" coins")?;
    let price_str = rest[..coins_idx].replace(',', "");
    let price: u64 = price_str.trim().parse().ok()?;
    Some((item_name, price))
}

/// Parse "[Auction] <buyer> bought <item> for <price> coins" → (buyer, item_name, price)
/// Pull the item name out of Hypixel's cancel confirmation, e.g.
/// `You canceled your auction for [Lvl 100] Hedgehog!`.
///
/// Deliberately anchored on "your auction for": the AH also broadcasts
/// `<player> cancelled an auction for <item>!` for other people's cancels, and
/// that must never be mistaken for our own.
fn parse_cancelled_auction_message(msg: &str) -> Option<String> {
    let idx = msg
        .find("your auction for ")
        .map(|i| i + "your auction for ".len())?;
    let item = msg[idx..].trim().trim_end_matches('!').trim();
    if item.is_empty() {
        None
    } else {
        Some(item.to_string())
    }
}

/// Last cancel we emitted an [`BotEvent::AuctionCancelled`] for, so the GUI
/// confirm-window path and the chat confirmation cannot both fire for the same
/// cancellation. Keyed by color-stripped lowercase item name.
static LAST_CANCEL_EMIT: Lazy<RwLock<Option<(String, std::time::Instant)>>> =
    Lazy::new(|| RwLock::new(None));

/// Window in which a second cancel event for the same item is treated as a
/// duplicate of the first rather than a new cancellation.
const CANCEL_EMIT_DEDUPE_SECS: u64 = 15;

/// Emit an `AuctionCancelled` event unless we just emitted one for this item.
/// Returns whether the event was sent.
fn emit_auction_cancelled(
    state: &BotClientState,
    item_name: String,
    starting_bid: u64,
    auction_uuid: Option<String>,
    source: &str,
) -> bool {
    let key = remove_mc_colors(&item_name).to_lowercase();
    {
        let mut last = LAST_CANCEL_EMIT.write();
        if let Some((prev_key, at)) = last.as_ref() {
            if *prev_key == key
                && at.elapsed() < std::time::Duration::from_secs(CANCEL_EMIT_DEDUPE_SECS)
            {
                debug!(
                    "[CancelAuction] Duplicate cancel event for '{}' from {} — already reported",
                    key, source
                );
                // The webhook/event is deduped, but a pending finder relist
                // must still be driven even if a manual cancel of the same
                // item fired within the dedupe window.
                maybe_schedule_relist_after_cancel(state, &item_name, starting_bid);
                return false;
            }
        }
        *last = Some((key, std::time::Instant::now()));
    }
    info!(
        "[CancelAuction] Auction cancelled ({}): '{}' @ {} coins",
        source, item_name, starting_bid
    );
    let _ = state.event_tx.send(BotEvent::AuctionCancelled {
        item_name: item_name.clone(),
        starting_bid,
        auction_uuid,
        purse: state.get_purse(),
    });
    maybe_schedule_relist_after_cancel(state, &item_name, starting_bid);
    true
}

fn normalize_relist_match_name(name: &str) -> String {
    remove_mc_colors(name).trim().to_lowercase()
}

/// Tolerant item-name match between finder/active-snapshot names and Hypixel
/// cancel chat text. Exact normalized names first; containment tolerates a
/// reforge/star decorator present on only one side, for names long enough not
/// to match an unrelated item.
fn relist_match_names(a: &str, b: &str) -> bool {
    let na = normalize_relist_match_name(a);
    let nb = normalize_relist_match_name(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    let (short, long) = if na.len() <= nb.len() {
        (na, nb)
    } else {
        (nb, na)
    };
    short.len() >= 4 && long.contains(&short)
}

/// Remove the just-cancelled listing from the cached Manage Auctions snapshot
/// so the finder's activeAuctions feed and active counters stop counting it
/// before the next GUI refresh.
fn remove_cancelled_auction_cache(state: &BotClientState, item_name: &str, starting_bid: u64) {
    let target = normalize_relist_match_name(item_name);
    if let Some(cached) = state.cached_my_auctions_json.read().clone() {
        if let Ok(mut arr) = serde_json::from_str::<Vec<serde_json::Value>>(&cached) {
            let before = arr.len();
            arr.retain(|entry| {
                let is_active = entry.get("status").and_then(|s| s.as_str()) == Some("active");
                if !is_active {
                    return true;
                }
                let name_matches = entry
                    .get("item_name")
                    .and_then(|s| s.as_str())
                    .map(|n| normalize_relist_match_name(n) == target)
                    .unwrap_or(false);
                if !name_matches {
                    return true;
                }
                let bid = entry
                    .get("starting_bid")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                starting_bid != 0 && bid != starting_bid
            });
            if arr.len() != before {
                if let Ok(updated) = serde_json::to_string(&arr) {
                    *state.cached_my_auctions_json.write() = Some(updated);
                }
                info!(
                    "[CancelAuction] Removed '{}' @ {} from cached auction snapshot ({} -> {})",
                    item_name,
                    starting_bid,
                    before,
                    arr.len()
                );
            }
        }
    }
    state
        .active_auction_listings
        .write()
        .remove(&normalize_relist_match_name(item_name));
}

/// Total item count in the cached player inventory matching `item_name`.
/// Uses the same tolerant name matching as cancel confirmation and sums each
/// slot's `count` so stacked items that merge into an existing stack still
/// register an increase when returned by a cancelled listing.
fn inventory_matching_item_count(inv_json: &str, item_name: &str) -> u64 {
    if item_name.trim().is_empty() {
        return 0;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(inv_json) else {
        return 0;
    };
    let Some(slots) = v.get("slots").and_then(|s| s.as_array()) else {
        return 0;
    };
    slots
        .iter()
        .filter_map(|slot| {
            let raw = slot
                .get("displayName")
                .and_then(|v| v.as_str())
                .or_else(|| slot.get("name").and_then(|v| v.as_str()))?;
            if !relist_match_names(raw, item_name) {
                return None;
            }
            let count = slot
                .get("count")
                .and_then(|c| c.as_u64())
                .filter(|c| *c > 0)
                .unwrap_or(1);
            Some(count)
        })
        .sum()
}

/// After a cancellation is confirmed, if it was a finder-driven relist, wait
/// for the returned item to appear in the cached inventory and then queue the
/// normal SellToAuction flow at the finder's new price.
fn maybe_schedule_relist_after_cancel(
    state: &BotClientState,
    cancelled_item: &str,
    cancelled_bid: u64,
) {
    let spec = {
        let mut pending = state.cancel_auction_relist.write();
        let matches = pending
            .as_ref()
            .map(|spec| {
                relist_match_names(&spec.item_name, cancelled_item)
                    && (cancelled_bid == 0
                        || spec.old_starting_bid == 0
                        || spec.old_starting_bid == cancelled_bid)
            })
            .unwrap_or(false);
        if matches {
            pending.take()
        } else {
            None
        }
    };
    let Some(spec) = spec else {
        return;
    };
    let resolved_bid = if cancelled_bid > 0 {
        cancelled_bid
    } else {
        spec.old_starting_bid
    };
    remove_cancelled_auction_cache(state, cancelled_item, resolved_bid);
    let Some(queue) = state.command_queue.read().clone() else {
        warn!(
            "[RelistAuction] No command queue available to relist '{}'",
            spec.item_name
        );
        return;
    };
    let inventory_json = state.cached_inventory_json.clone();
    let baseline = state
        .cancel_auction_inventory_baseline
        .write()
        .take()
        .unwrap_or(0);
    let item_name = spec.item_name.clone();
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(8);
        let mut found = false;
        while tokio::time::Instant::now() < deadline {
            if let Some(inv) = inventory_json.read().clone() {
                if inventory_matching_item_count(&inv, &item_name) > baseline {
                    found = true;
                    break;
                }
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }
        if !found {
            warn!(
                "[RelistAuction] '{}' did not reappear in cached inventory within 8s — not re-listing",
                item_name
            );
            return;
        }
        info!(
            "[RelistAuction] Re-listing '{}' at {} coins for {}h (was {})",
            item_name, spec.new_starting_bid, spec.duration_hours, spec.old_starting_bid
        );
        queue.enqueue(
            crate::types::CommandType::SellToAuction {
                item_name,
                starting_bid: spec.new_starting_bid,
                duration_hours: spec.duration_hours,
                item_slot: None,
                item_id: spec.item_id,
                priced_count: spec.priced_count.max(1),
            },
            crate::types::CommandPriority::Normal,
            false,
        );
    });
}

fn parse_sold_message(msg: &str) -> Option<(String, String, u64)> {
    // "[Auction] <buyer> bought <item> for <price> coins"
    let after = msg.strip_prefix("[Auction] ")?;
    let bought_idx = after.find(" bought ")?;
    let buyer = after[..bought_idx].to_string();
    let rest = &after[bought_idx + 8..];
    let for_idx = rest.rfind(" for ")?;
    let item_name = rest[..for_idx].to_string();
    let rest2 = &rest[for_idx + 5..];
    let coins_idx = rest2.find(" coins")?;
    let price_str = rest2[..coins_idx].replace(',', "");
    let price: u64 = price_str.trim().parse().ok()?;
    Some((buyer, item_name, price))
}

#[cfg(test)]
fn parse_claimed_sold_event_from_lore(
    item_name: &str,
    lore: &[String],
) -> Option<(String, u64, String)> {
    if lore.is_empty() {
        return None;
    }
    let combined = lore.join("\n");
    let combined_lower = combined.to_lowercase();
    let sold_status = (combined_lower.contains("status:") && combined_lower.contains("sold"))
        || combined_lower.contains("sold for");
    if !sold_status {
        return None;
    }

    let price_caps = SOLD_FOR_PRICE_RE.captures(&combined)?;
    let price_match = price_caps.get(1)?;
    let price: u64 = price_match.as_str().replace(',', "").trim().parse().ok()?;

    let buyer = SOLD_BUYER_RE
        .captures(&combined)
        .and_then(|caps| caps.get(1).map(|m| m.as_str().trim().to_string()))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "Unknown".to_string());

    Some((item_name.to_string(), price, buyer))
}

fn pending_purchase_names_match(a: &str, b: &str) -> bool {
    let na = normalize_relist_match_name(a);
    let nb = normalize_relist_match_name(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    let (short, long) = if na.len() <= nb.len() {
        (na, nb)
    } else {
        (nb, na)
    };
    short.len() >= 4 && long.contains(&short)
}

fn push_pending_purchase(state: &BotClientState, auction_uuid: String, item_name: Option<String>) {
    let mut pending = state.pending_purchases.write();
    let now = std::time::Instant::now();
    pending.retain(|(_, _, at)| {
        now.saturating_duration_since(*at) < std::time::Duration::from_secs(20)
    });
    if item_name.is_none() {
        // A new manually-opened /viewauction supersedes an earlier unnamed one.
        pending.retain(|(_, name, _)| name.is_some());
    }
    while pending.len() >= 16 {
        pending.pop_front();
    }
    pending.push_back((auction_uuid, item_name, now));
}

fn take_pending_purchase_uuid(state: &BotClientState, item_name: &str) -> Option<String> {
    let mut pending = state.pending_purchases.write();
    let now = std::time::Instant::now();
    pending.retain(|(_, _, at)| {
        now.saturating_duration_since(*at) < std::time::Duration::from_secs(20)
    });
    let idx = pending
        .iter()
        .position(|(_, name, _)| {
            name.as_deref()
                .is_some_and(|name| pending_purchase_names_match(name, item_name))
        })
        .or_else(|| {
            if pending.len() == 1 {
                Some(0)
            } else {
                pending.iter().position(|(_, name, _)| name.is_none())
            }
        });
    idx.and_then(|i| pending.remove(i))
        .map(|(auction_uuid, _, _)| auction_uuid)
}

fn clear_pending_purchases(state: &BotClientState) {
    state.pending_purchases.write().clear();
}

/// Extract UUID from a message that might contain "/viewauction <UUID>".
/// Works in both plain-text context (UUID ends at whitespace) and JSON context
/// (UUID ends at `"` after the value string, e.g. from a serialized clickEvent).
/// Minecraft UUIDs consist only of hex digits and dashes, so `"` is never a valid
/// UUID character — using it as a terminator is unconditionally safe.
fn extract_viewauction_uuid(msg: &str) -> Option<String> {
    let idx = msg.find("/viewauction ")?;
    let rest = &msg[idx + 13..];
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '"')
        .unwrap_or(rest.len());
    let uuid = rest[..end].trim().to_string();
    if uuid.is_empty() {
        None
    } else {
        Some(uuid)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn config_watchdog_restarts_only_a_phase_stuck_past_the_limit() {
        use super::{ConfigStall, ConfigStallWatchdog, CONFIG_STALL_LIMIT};
        use azalea_protocol::packets::ConnectionProtocol::{Configuration, Game, Login};
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let mut dog = ConfigStallWatchdog::default();

        assert_eq!(dog.observe(Some(Game), at(0)), ConfigStall::InGame);
        // A normal transfer: in configuration for a few seconds, then back.
        assert_eq!(
            dog.observe(Some(Configuration), at(3)),
            ConfigStall::Waiting
        );
        assert_eq!(
            dog.observe(Some(Configuration), at(9)),
            ConfigStall::Waiting
        );
        assert_eq!(dog.observe(Some(Game), at(12)), ConfigStall::InGame);
        // The clock restarts with each phase, it does not add them up.
        assert_eq!(
            dog.observe(Some(Configuration), at(30)),
            ConfigStall::Waiting
        );
        assert_eq!(
            dog.observe(Some(Configuration), at(59)),
            ConfigStall::Waiting
        );
        assert_eq!(
            dog.observe(Some(Configuration), at(60)),
            ConfigStall::Stuck(CONFIG_STALL_LIMIT)
        );
        // No connection (disconnected) or another state resets the clock.
        let mut dog = ConfigStallWatchdog::default();
        assert_eq!(
            dog.observe(Some(Configuration), at(0)),
            ConfigStall::Waiting
        );
        assert_eq!(dog.observe(None, at(20)), ConfigStall::Waiting);
        assert_eq!(
            dog.observe(Some(Configuration), at(40)),
            ConfigStall::Waiting
        );
        assert_eq!(dog.observe(Some(Login), at(50)), ConfigStall::Waiting);
        assert_eq!(
            dog.observe(Some(Configuration), at(79)),
            ConfigStall::Waiting
        );
    }

    #[test]
    fn raw_game_writes_only_in_game_state() {
        use azalea_protocol::packets::ConnectionProtocol::{Configuration, Game, Login};
        assert!(super::raw_game_write_allowed(Game, "click"));
        assert!(!super::raw_game_write_allowed(Configuration, "click"));
        assert!(!super::raw_game_write_allowed(Login, "click"));
    }

    #[test]
    fn no_reactive_confirm_once_escrow_started() {
        // 20:12:01 case: pre-click landed, escrow seen, window still open at 250 ms.
        assert!(!super::reactive_confirm_due(false, true, true));
    }

    #[test]
    fn reactive_confirm_when_pre_click_was_dropped() {
        assert!(super::reactive_confirm_due(false, false, true));
        assert!(!super::reactive_confirm_due(false, false, false));
        assert!(!super::reactive_confirm_due(true, false, true));
    }

    fn lore_lines(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| line.to_string()).collect()
    }

    #[test]
    fn expired_bin_is_claimable() {
        // live Manage Auctions lore, 2026-11-14
        assert!(super::is_claimable_auction_lore(&lore_lines(&[
            "Seller: thomsonkills",
            "Buy it now: 9,900,250 coins",
            "",
            "This is your own auction!",
            "",
            "Status: Expired!",
            "",
            "Click to inspect!",
        ])));
    }

    #[test]
    fn sold_bin_is_claimable() {
        assert!(super::is_claimable_auction_lore(&lore_lines(&[
            "Seller: thomsonkills",
            "Buyer: someone",
            "Buy it now: 1,250,000 coins",
            "",
            "Status: Sold!",
            "Click to inspect!",
        ])));
    }

    #[test]
    fn active_bin_is_not_claimable() {
        assert!(!super::is_claimable_auction_lore(&lore_lines(&[
            "Seller: thomsonkills",
            "Buy it now: 9,900,250 coins",
            "",
            "Ends in: 13h 59m",
            "",
            "Click to inspect!",
        ])));
        assert!(!super::is_claimable_auction_lore(&[]));
    }

    #[test]
    fn ended_auction_without_status_line_is_claimable() {
        assert!(super::is_claimable_auction_lore(&lore_lines(&[
            "Seller: thomsonkills",
            "Highest bid: 500,000 coins",
            "Auction ended!",
            "Click to claim!",
        ])));
    }

    #[test]
    fn stack_priced_for_whole_stack_lists() {
        // finder prices the 32x Kat Flower stack as a whole
        assert!(!super::stack_price_mismatch(32, 32));
    }

    #[test]
    fn stack_with_per_unit_price_refuses() {
        // COFL createAuction per-unit price on a 32x stack
        assert!(super::stack_price_mismatch(32, 1));
        assert!(super::stack_price_mismatch(2, 1));
        // finder priced 32 but the slot now holds 31
        assert!(super::stack_price_mismatch(31, 32));
    }

    #[test]
    fn single_item_lists() {
        assert!(!super::stack_price_mismatch(1, 1));
        // missing/zero priced count is treated as 1
        assert!(!super::stack_price_mismatch(1, 0));
    }

    #[tokio::test]
    async fn listing_cleanup_follows_confirm_to_auction_view() {
        use super::{listing_close_target, BotEventHandlers};
        let handlers = BotEventHandlers::new();
        handlers
            .handle_window_open(16, "Generic9x3", "Confirm BIN Auction")
            .await;
        assert_eq!(listing_close_target(&handlers, 16, Some(16)), Some(16));
        handlers
            .handle_window_open(17, "Generic9x6", "BIN Auction View")
            .await;
        assert_eq!(listing_close_target(&handlers, 16, Some(17)), Some(17));
        handlers.handle_window_close().await;
        assert_eq!(listing_close_target(&handlers, 16, Some(17)), None);
    }

    #[tokio::test]
    async fn listing_cleanup_leaves_unrelated_or_stale_views_alone() {
        use super::{listing_close_target, BotEventHandlers};
        let handlers = BotEventHandlers::new();
        handlers
            .handle_window_open(17, "Generic9x6", "Manage Auctions")
            .await;
        assert_eq!(listing_close_target(&handlers, 16, Some(17)), None);
        handlers
            .handle_window_open(18, "Generic9x6", "BIN Auction View")
            .await;
        assert_eq!(listing_close_target(&handlers, 16, Some(18)), None);
        handlers
            .handle_window_open(1, "Generic9x6", "BIN Auction View")
            .await;
        assert_eq!(listing_close_target(&handlers, 100, Some(1)), Some(1));
        for live in [None, Some(0), Some(2)] {
            assert_eq!(listing_close_target(&handlers, 100, live), None);
        }
    }

    #[test]
    fn next_container_id_wraps_at_100_like_hypixel() {
        assert_eq!(super::next_container_id(1), 2);
        assert_eq!(super::next_container_id(99), 100);
        // Hypixel wraps 100 -> 1; 101 never exists.
        assert_eq!(super::next_container_id(100), 1);
        // Defensive: anything above 100 also restarts at 1.
        assert_eq!(super::next_container_id(255), 1);
    }

    #[test]
    fn bed_skip_rechecks_clock_at_send() {
        use super::{BedSkipPlan, Reading};
        use std::time::Duration;
        let start = Reading::now();
        let second = Duration::from_secs(1);
        let plan = BedSkipPlan {
            planned_at: start,
            send_at: start.monotonic + second,
            target: start.wall + second,
        };
        let due = Reading {
            wall: plan.target,
            monotonic: plan.send_at,
        };
        assert!(!start.verified(None));
        assert!(start.verified(Some(start)));
        assert!(plan.allows_pair(due, Some(start), false));
        assert!(!plan.allows_pair(due, None, false));
        assert!(!plan.allows_pair(due, Some(start), true));
        let at_refresh = Reading {
            wall: start.wall + Duration::from_secs(30),
            monotonic: start.monotonic + Duration::from_secs(30),
        };
        assert!(plan.allows_pair(at_refresh, Some(start), false));
        assert!(!plan.allows_pair(at_refresh, None, false));
        let stale = Reading {
            wall: at_refresh.wall + second,
            monotonic: at_refresh.monotonic + second,
        };
        assert!(!plan.allows_pair(stale, Some(start), false));
        assert!(plan.allows_pair(stale, Some(at_refresh), false));
        for wall in [
            due.wall + Duration::from_millis(3),
            due.wall - Duration::from_millis(1),
        ] {
            let stepped = Reading { wall, ..due };
            assert!(!plan.allows_pair(stepped, Some(stepped), false));
        }
    }

    #[test]
    fn bed_skip_pair_goes_out_after_purchase_at_never_before() {
        use super::{bed_skip_send_in_ms, BED_SKIP_AFTER_PURCHASE_AT_MS, BED_SKIP_MAX_AHEAD_MS};
        assert_eq!(
            bed_skip_send_in_ms(1_000),
            Some(1_000 + BED_SKIP_AFTER_PURCHASE_AT_MS)
        );
        assert_eq!(
            bed_skip_send_in_ms(1),
            Some(1 + BED_SKIP_AFTER_PURCHASE_AT_MS)
        );
        // A bed still up at or after purchaseAt: the timestamp or this clock is
        // off, so no Confirm pre-click is aimed with it.
        assert_eq!(bed_skip_send_in_ms(0), None);
        assert_eq!(bed_skip_send_in_ms(-40), None);
        assert_eq!(bed_skip_send_in_ms(i64::MIN), None);
        // A garbage far-future purchaseAt can't overflow the send instant.
        assert_eq!(
            bed_skip_send_in_ms(BED_SKIP_MAX_AHEAD_MS as i64),
            Some(BED_SKIP_MAX_AHEAD_MS + BED_SKIP_AFTER_PURCHASE_AT_MS)
        );
        assert_eq!(bed_skip_send_in_ms(BED_SKIP_MAX_AHEAD_MS as i64 + 1), None);
        assert_eq!(bed_skip_send_in_ms(i64::MAX), None);
    }

    #[test]
    fn bed_skip_needs_purchase_at_to_agree_with_the_bed_countdown() {
        use super::purchase_at_matches_countdown;
        // No readable countdown does not veto.
        assert!(purchase_at_matches_countdown(42_000, None));
        // "0:42" with purchaseAt 42.4 s or 41.2 s away: whole-second rounding.
        assert!(purchase_at_matches_countdown(42_400, Some(42)));
        assert!(purchase_at_matches_countdown(41_200, Some(42)));
        // Right at the tolerance either way.
        assert!(purchase_at_matches_countdown(43_500, Some(42)));
        assert!(purchase_at_matches_countdown(40_500, Some(42)));
        // A purchaseAt (or clock) off by seconds is not trusted.
        assert!(!purchase_at_matches_countdown(43_501, Some(42)));
        assert!(!purchase_at_matches_countdown(10_000, Some(42)));
        assert!(!purchase_at_matches_countdown(42_000, Some(5)));
    }

    #[test]
    fn bed_skip_waits_two_round_trips_and_a_margin_before_calling_a_miss() {
        use super::bed_skip_settle_ms;
        assert_eq!(bed_skip_settle_ms(0), 1_000);
        assert_eq!(bed_skip_settle_ms(5), 1_010);
        assert_eq!(bed_skip_settle_ms(150), 1_300);
        // The Confirm Purchase handler waits this out before its reactive click,
        // so it stays near two round trips.
        assert!(bed_skip_settle_ms(150) < 1_500);
        assert_eq!(bed_skip_settle_ms(u64::MAX), u64::MAX);
    }

    #[test]
    fn confirm_miss_waits_one_trip_for_a_bed_skip_pair_still_in_flight() {
        use super::{
            bed_skip_pair_confirm_due, bed_skip_settle_after_send, confirm_miss_at,
            BED_SKIP_DEFAULT_RTT_MS, CONFIRM_PRECLICK_MISS_MS,
        };
        let opened = tokio::time::Instant::now();
        let base = opened + tokio::time::Duration::from_millis(CONFIRM_PRECLICK_MISS_MS);
        // No pair: unchanged from the nugget pre-click rule.
        assert_eq!(confirm_miss_at(opened, None), base);
        // The pair's Confirm rides with its refused Buy, so it is applied at
        // most one trip after the pair was sent: the bound is exactly that,
        // plus the miss margin, and the reactive click is held to it. Not to the
        // trip's settle window, which is generous on purpose.
        let sent = opened - tokio::time::Duration::from_millis(100);
        let due = bed_skip_pair_confirm_due(sent);
        // Never sooner than one trip plus the miss margin; a live ping only
        // pushes it out.
        assert!(
            due.duration_since(sent)
                >= tokio::time::Duration::from_millis(
                    BED_SKIP_DEFAULT_RTT_MS + CONFIRM_PRECLICK_MISS_MS
                )
        );
        assert_eq!(confirm_miss_at(opened, Some(due)), due);
        assert!(due > opened, "a pair sent 100 ms ago can still land");
        assert!(
            due < bed_skip_settle_after_send(sent),
            "the handler's bound must be tighter than the trip's settle window"
        );
        // Past one trip the pair has resolved either way: back to the base.
        let old = opened - tokio::time::Duration::from_secs(30);
        assert_eq!(
            confirm_miss_at(opened, Some(bed_skip_pair_confirm_due(old))),
            base
        );
    }

    #[test]
    fn instant_buy_takes_the_first_auction_view_then_reads_its_slot_31() {
        use super::{instant_buy_step, InstantBuyStep, INSTANT_BUY_AWAIT_VIEW, INSTANT_BUY_OFF};
        use azalea::registry::builtin::MenuKind;
        use azalea_chat::FormattedText;
        use azalea_inventory::ItemStack;
        use azalea_protocol::packets::game::{
            c_container_close::ClientboundContainerClose,
            c_container_set_content::ClientboundContainerSetContent,
            c_container_set_slot::ClientboundContainerSetSlot,
            c_open_screen::ClientboundOpenScreen, ClientboundGamePacket as P,
        };

        let open = |container_id| {
            P::OpenScreen(ClientboundOpenScreen {
                container_id,
                menu_type: MenuKind::Generic9x6,
                title: FormattedText::from("ignored, the title closure decides"),
            })
        };
        let content = |container_id| {
            P::ContainerSetContent(ClientboundContainerSetContent {
                container_id,
                state_id: 1,
                items: Vec::new(),
                carried_item: ItemStack::Empty,
            })
        };
        let set_slot = |container_id, slot| {
            P::ContainerSetSlot(ClientboundContainerSetSlot {
                container_id,
                state_id: 2,
                slot,
                item_stack: ItemStack::Empty,
            })
        };
        let close = P::ContainerClose(ClientboundContainerClose { container_id: 12 });
        let step = |stage, packet: &P, title: &str| {
            let title = title.to_string();
            instant_buy_step(stage, packet, move |_| title)
        };
        let bin_view = "BIN Auction View";

        // Not armed: nothing is ours.
        assert_eq!(
            step(INSTANT_BUY_OFF, &open(12), bin_view),
            InstantBuyStep::Ignore
        );
        assert_eq!(
            step(INSTANT_BUY_OFF, &content(12), bin_view),
            InstantBuyStep::Ignore
        );

        // Armed: the first window decides.
        assert_eq!(
            step(INSTANT_BUY_AWAIT_VIEW, &open(12), bin_view),
            InstantBuyStep::AwaitSlot(12)
        );
        assert_eq!(
            step(INSTANT_BUY_AWAIT_VIEW, &open(12), "Auction View"),
            InstantBuyStep::AwaitSlot(12)
        );
        assert_eq!(
            step(INSTANT_BUY_AWAIT_VIEW, &open(12), "Auction House"),
            InstantBuyStep::Disarm
        );
        assert_eq!(
            step(INSTANT_BUY_AWAIT_VIEW, &open(0), bin_view),
            InstantBuyStep::Disarm
        );
        // Slot data before the view opened is someone else's.
        assert_eq!(
            step(INSTANT_BUY_AWAIT_VIEW, &content(12), bin_view),
            InstantBuyStep::Ignore
        );

        // The view is open: only its own content and its slot 31 count.
        assert_eq!(
            step(12, &content(12), bin_view),
            InstantBuyStep::ReadSlot(12)
        );
        assert_eq!(
            step(12, &set_slot(12, 31), bin_view),
            InstantBuyStep::ReadSlot(12)
        );
        assert_eq!(
            step(12, &set_slot(12, 30), bin_view),
            InstantBuyStep::Ignore
        );
        assert_eq!(step(12, &content(13), bin_view), InstantBuyStep::Ignore);
        assert_eq!(step(12, &set_slot(0, 31), bin_view), InstantBuyStep::Ignore);
        // A second window or a close before slot 31 arrived ends it.
        assert_eq!(step(12, &open(13), bin_view), InstantBuyStep::Disarm);
        assert_eq!(step(12, &close, bin_view), InstantBuyStep::Disarm);

        // The title is only parsed for an OpenScreen.
        assert_eq!(
            instant_buy_step(12, &content(12), |_| unreachable!("title parsed")),
            InstantBuyStep::ReadSlot(12)
        );
    }

    #[test]
    fn only_a_hand_sent_viewauction_arms_the_idle_auto_buy() {
        use super::is_viewauction_command as is_view;
        assert!(is_view("/viewauction fbec42c4675540d589ee28345f6cb515"));
        assert!(is_view("/ViewAuction fbec42c4675540d589ee28345f6cb515"));
        assert!(is_view("  /viewauction abc"));
        assert!(!is_view("/viewauction"));
        assert!(!is_view("/ah"));
        assert!(!is_view("/viewauctions abc"));
        assert!(!is_view("/tip SuburbanCelery smash"));
        assert!(!is_view("/bz §cred Gift"));
    }

    /// Live 2026-12-01 05:44:37: a claim's own expired-auction view opened while
    /// Idle with no `/viewauction` behind it and was run through the buy flow.
    #[test]
    fn idle_auction_view_needs_a_recent_viewauction() {
        use super::{manual_viewauction_armed as armed, MANUAL_VIEWAUCTION_TTL};
        let now = std::time::Instant::now();
        assert!(!armed(None, now), "nothing armed: a claim or stray view");
        assert!(armed(Some(now), now));
        assert!(armed(Some(now - MANUAL_VIEWAUCTION_TTL), now));
        assert!(!armed(
            Some(now - MANUAL_VIEWAUCTION_TTL - std::time::Duration::from_millis(1)),
            now
        ));
    }

    /// Live 2026-11-16 02:03:22: the third bed click on window 9 opened
    /// Confirm Purchase as window 10. Slot 31 of that menu is an empty
    /// inventory slot, which the old loop read as "window closed": it sent a
    /// close for 9, Hypixel closed Confirm Purchase, and the flip was lost.
    #[test]
    fn bed_loop_hands_off_when_confirm_purchase_opens() {
        assert_eq!(super::bed_window_change(9, 9), None);
        assert_eq!(
            super::bed_window_change(10, 9),
            Some(super::BedWindowChange::Replaced)
        );
        // Hypixel's id wrap: 100 -> 1.
        assert_eq!(
            super::bed_window_change(1, 100),
            Some(super::BedWindowChange::Replaced)
        );
    }

    #[test]
    fn bed_loop_sends_no_close_after_a_server_close() {
        assert_eq!(
            super::bed_window_change(0, 9),
            Some(super::BedWindowChange::Closed)
        );
    }
    use super::*;
    use azalea::registry::builtin::ItemKind;
    use azalea_inventory::components::MapId;
    use azalea_inventory::ItemStack;
    use azalea_inventory::ItemStackData;

    #[test]
    fn test_parse_bazaar_filled_buy_order() {
        let msg = "[Bazaar] Your Buy Order for Kuudra Mandible was filled!";
        let result = parse_bazaar_filled_notification(msg);
        assert_eq!(result, Some(("Kuudra Mandible".to_string(), true)));
    }

    #[test]
    fn test_parse_bazaar_filled_sell_offer() {
        let msg = "[Bazaar] Your Sell Offer for Perfect Ruby Gemstone was filled!";
        let result = parse_bazaar_filled_notification(msg);
        assert_eq!(result, Some(("Perfect Ruby Gemstone".to_string(), false)));
    }

    #[test]
    fn test_parse_bazaar_filled_no_match() {
        let msg = "[Bazaar] Order placed successfully!";
        let result = parse_bazaar_filled_notification(msg);
        assert_eq!(result, None);
    }

    #[test]
    fn test_parse_bazaar_filled_not_bazaar() {
        let msg = "Your Buy Order for Diamond was filled!";
        let result = parse_bazaar_filled_notification(msg);
        assert_eq!(result, None);
    }

    #[test]
    fn test_parse_purchased_message() {
        let msg = "You purchased Gemstone Fuel Tank for 40,000,000 coins!";
        let result = parse_purchased_message(msg);
        assert_eq!(result, Some(("Gemstone Fuel Tank".to_string(), 40_000_000)));
    }

    #[test]
    fn test_parse_purchased_message_simple_price() {
        let msg = "You purchased Dirt for 100 coins!";
        let result = parse_purchased_message(msg);
        assert_eq!(result, Some(("Dirt".to_string(), 100)));
    }

    #[test]
    fn test_parse_sold_message() {
        let msg = "[Auction] SomePlayer bought Gemstone Fuel Tank for 45,000,000 coins!";
        let result = parse_sold_message(msg);
        assert_eq!(
            result,
            Some((
                "SomePlayer".to_string(),
                "Gemstone Fuel Tank".to_string(),
                45_000_000
            ))
        );
    }

    #[test]
    fn test_parse_claimed_sold_event_from_lore_with_buyer() {
        let lore = vec![
            "Status: Sold!".to_string(),
            "Sold for: 45,000,000 coins".to_string(),
            "Buyer: SomePlayer".to_string(),
            "Click to claim".to_string(),
        ];
        let result = parse_claimed_sold_event_from_lore("Gemstone Fuel Tank", &lore);
        assert_eq!(
            result,
            Some((
                "Gemstone Fuel Tank".to_string(),
                45_000_000,
                "SomePlayer".to_string()
            ))
        );
    }

    #[test]
    fn test_parse_claimed_sold_event_from_lore_without_buyer() {
        let lore = vec![
            "Status: Sold!".to_string(),
            "Sold for 1,000,000 coins".to_string(),
        ];
        let result = parse_claimed_sold_event_from_lore("Golden Pickaxe", &lore);
        assert_eq!(
            result,
            Some((
                "Golden Pickaxe".to_string(),
                1_000_000,
                "Unknown".to_string()
            ))
        );
    }

    #[test]
    fn test_parse_claimed_sold_event_from_lore_non_sold() {
        let lore = vec!["Status: Active".to_string(), "Ends in: 5m".to_string()];
        let result = parse_claimed_sold_event_from_lore("Golden Pickaxe", &lore);
        assert!(result.is_none());
    }

    #[test]
    fn test_extract_viewauction_uuid() {
        let msg = "click /viewauction 26e353e9556a4b9791f5e03710ddc505 to view";
        let result = extract_viewauction_uuid(msg);
        assert_eq!(result, Some("26e353e9556a4b9791f5e03710ddc505".to_string()));
    }

    #[test]
    fn test_extract_viewauction_uuid_json_context() {
        // Simulates the JSON representation of a Hypixel sold-auction chat message where
        // the UUID sits inside a clickEvent value string, terminated by a JSON quote.
        let json = r#"{"text":"[Auction] Buyer bought Item for 1,000 coins ","extra":[{"text":"CLICK","clickEvent":{"action":"run_command","value":"/viewauction abc123def456"}}]}"#;
        let result = extract_viewauction_uuid(json);
        assert_eq!(result, Some("abc123def456".to_string()));
    }

    #[test]
    fn test_extract_viewauction_uuid_end_of_string() {
        // UUID at the very end of the string (no trailing delimiter)
        let msg = "/viewauction myuuid";
        let result = extract_viewauction_uuid(msg);
        assert_eq!(result, Some("myuuid".to_string()));
    }

    #[test]
    fn test_remove_mc_colors() {
        assert_eq!(remove_mc_colors("§aHello §r§bWorld"), "Hello World");
        assert_eq!(remove_mc_colors("No colors"), "No colors");
    }

    #[test]
    fn test_parse_bed_remaining_secs_from_text() {
        assert_eq!(parse_bed_remaining_secs_from_text("Ends in 0:45"), Some(45));
        assert_eq!(
            parse_bed_remaining_secs_from_text("Purchase in 1m 05s"),
            Some(65)
        );
        assert_eq!(
            parse_bed_remaining_secs_from_text("Grace period: 59s"),
            Some(59)
        );
        assert_eq!(parse_bed_remaining_secs_from_text("No time here"), None);
    }

    #[test]
    fn test_extract_grace_seconds_from_lore() {
        // A listing inside Hypixel's post-listing grace period.
        assert_eq!(
            extract_grace_seconds_from_lore(&[
                "§7Buy it now: §65,000,000 coins".to_string(),
                "§cCan be bought in §e20s".to_string(),
            ]),
            Some(20)
        );
        assert_eq!(
            extract_grace_seconds_from_lore(&["Auction can be bought in 20 seconds".to_string()]),
            Some(20)
        );
        // A price earlier on the line must not be read as the countdown.
        assert_eq!(
            extract_grace_seconds_from_lore(&[
                "§7Buy it now: §620,000,000 coins — can be bought in §e5s".to_string()
            ]),
            Some(5)
        );
        // An ordinary, already-buyable listing has no grace countdown.
        assert_eq!(
            extract_grace_seconds_from_lore(&[
                "§7Buy it now: §65,000,000 coins".to_string(),
                "§7Ends in: §e1d 4h".to_string(),
            ]),
            None
        );
    }

    /// Byte-exact lore from the live bot, 2026-11-19 18:39, right after
    /// "BIN Auction started for Copper Talisman!". Hypixel now words the grace
    /// period "Can buy in: 18s"; that used to log "UNPARSABLE time".
    fn live_grace_lore(countdown: &str) -> Vec<String> {
        [
            "Accessory Power: +3",
            "",
            "Garden Visitors are 4% more likely to",
            "be RARE or higher.",
            "",
            "Works while in Accessory Bag!",
            "COMMON ACCESSORY",
            "-----------------",
            "Seller: thomsonkills",
            "Buy it now: 15,625,000 coins",
            "",
            "This is your own auction!",
            "",
            countdown,
            "",
            "Click to inspect!",
        ]
        .iter()
        .map(|l| l.to_string())
        .collect()
    }

    #[test]
    fn test_can_buy_in_is_the_grace_period() {
        let lore = live_grace_lore("Can buy in: 18s");
        let combined = lore.join("\n").to_lowercase();
        assert!(is_grace_period_lore(&combined));
        assert_eq!(extract_grace_seconds_from_lore(&lore), Some(18));
        assert_eq!(
            extract_grace_seconds_from_lore(&live_grace_lore("Can buy in: 05s")),
            Some(5)
        );
        // The price line must not be read as the countdown.
        assert_eq!(extract_price_from_lore(&lore), Some(15_625_000));
        assert_eq!(extract_time_remaining_from_lore(&lore), None);
        // Coloured variant.
        assert_eq!(
            extract_grace_seconds_from_lore(&["§cCan buy in: §e12s".to_string()]),
            Some(12)
        );
        // "Buy it now" alone is not a grace period.
        assert!(!is_grace_period_lore("buy it now: 15,625,000 coins"));
    }

    #[test]
    fn test_auction_deadlines_are_absolute() {
        let now = 1_000_000_000_000;
        // Ordinary listing: end from "Ends in", no grace.
        assert_eq!(
            auction_deadlines(now, Some(3600), None, None),
            (Some(now + 3_600_000), None)
        );
        // Grace listing with no "Ends in": end comes from our own listing record.
        let listed_end = now + 6 * 3_600_000 - 2_000;
        assert_eq!(
            auction_deadlines(now, None, Some(18), Some(listed_end)),
            (Some(listed_end), Some(now + 18_000))
        );
        // Grace listing we never saw go up: end stays unknown.
        assert_eq!(
            auction_deadlines(now, None, Some(18), None),
            (None, Some(now + 18_000))
        );
        // A parsed "Ends in" wins over the listing record.
        assert_eq!(
            auction_deadlines(now, Some(60), Some(5), Some(listed_end)),
            (Some(now + 60_000), Some(now + 5_000))
        );
        // The listing record is only a grace-period fallback.
        assert_eq!(
            auction_deadlines(now, None, None, Some(listed_end)),
            (None, None)
        );
    }

    #[test]
    fn test_listing_time_matches_the_manage_auctions_entry() {
        let t0 = 2_000_000_000_000;
        // Chat name (colour-stripped) vs. the coloured GUI display name.
        note_listing_time("[Lvl 100] Snowman TEST", 35_469_823, 6, t0);
        assert_eq!(
            listing_end_ms("§6[Lvl 100] Snowman TEST", 35_469_823),
            Some(t0 + 6 * 3_600_000)
        );
        // Same item at another price is another listing.
        assert_eq!(listing_end_ms("[Lvl 100] Snowman TEST", 35_000_000), None);
        // Records past their end are pruned on the next insert.
        note_listing_time("Other Item TEST", 1, 1, t0 + 7 * 3_600_000);
        assert_eq!(listing_end_ms("[Lvl 100] Snowman TEST", 35_469_823), None);
    }

    #[test]
    fn test_grace_period_lore_is_not_mistaken_for_an_ended_auction() {
        // The bug: a freshly listed auction has no "Ends in:" line yet, so the
        // time extractor found nothing. It must stay recognisable as a real
        // auction slot and must NOT report a time of zero.
        let combined = "buy it now: 5,000,000 coins\ncan be bought in 20s".to_string();
        assert!(is_grace_period_lore(&combined));
        assert!(!contains_word_ended(&combined));
        assert!(!combined.contains("expired"));
        assert_eq!(
            extract_time_remaining_from_lore(&["§cCan be bought in §e20s".to_string()]),
            None,
            "grace lore carries no 'Ends in', so the remaining time is UNKNOWN"
        );
    }

    #[test]
    fn test_is_terminal_purchase_failure_message() {
        assert!(is_terminal_purchase_failure_message(
            "You didn't participate in this auction!"
        ));
        assert!(is_terminal_purchase_failure_message(
            "This auction wasn't found!"
        ));
        assert!(is_terminal_purchase_failure_message(
            "This auction has expired!"
        ));
        assert!(is_terminal_purchase_failure_message(
            "You don't have the space required to claim that!"
        ));
        assert!(is_terminal_purchase_failure_message(
            "Your inventory is full!"
        ));
        assert!(!is_terminal_purchase_failure_message(
            "Putting coins in escrow..."
        ));
    }

    #[test]
    fn parses_the_cancel_confirmation_hypixel_actually_sends() {
        // Real line from a prod log, alongside the AH broadcast that accompanies
        // it — only the personal one may produce a cancel event.
        assert_eq!(
            parse_cancelled_auction_message("You canceled your auction for [Lvl 100] Hedgehog!")
                .as_deref(),
            Some("[Lvl 100] Hedgehog")
        );
        assert_eq!(
            parse_cancelled_auction_message("You cancelled your auction for Hyperion!").as_deref(),
            Some("Hyperion")
        );
        // Someone else's cancel, broadcast to the co-op/party: "an", not "your".
        assert_eq!(
            parse_cancelled_auction_message(
                "[MVP+] sung_drip_wooooo cancelled an auction for [Lvl 100] Hedgehog!"
            ),
            None
        );
        assert_eq!(
            parse_cancelled_auction_message("You canceled your auction for "),
            None
        );
    }

    #[test]
    fn test_is_my_auctions_window_title() {
        assert!(is_my_auctions_window_title("Manage Auctions"));
        assert!(is_my_auctions_window_title("My Auctions"));
        assert!(!is_my_auctions_window_title("Auction House"));
    }

    #[test]
    fn test_bazaar_orders_window_title_variants() {
        assert!(is_bazaar_orders_window_title("Manage Orders"));
        assert!(is_bazaar_orders_window_title("Your Orders"));
        assert!(is_bazaar_orders_window_title("Your Bazaar Orders"));
        assert!(!is_bazaar_orders_window_title("Bazaar"));
    }

    #[test]
    fn test_bazaar_order_entry_name_variants() {
        assert!(is_bazaar_order_entry_name("BUY ENCHANTED DIAMOND"));
        assert!(is_bazaar_order_entry_name("SELL ENCHANTED DIAMOND"));
        assert!(is_bazaar_order_entry_name("Buy Order: ENCHANTED DIAMOND"));
        assert!(is_bazaar_order_entry_name("Sell Offer: ENCHANTED DIAMOND"));
        assert!(is_bazaar_order_entry_name("buy order: enchanted diamond"));
        assert!(is_bazaar_order_entry_name("sell offer: enchanted diamond"));
        assert!(!is_bazaar_order_entry_name("Buy OrderX ENCHANTED DIAMOND"));
        assert!(!is_bazaar_order_entry_name("Sell OfferY ENCHANTED DIAMOND"));
        assert!(!is_bazaar_order_entry_name("Booster Cookie"));
    }

    #[test]
    fn test_is_buy_bazaar_order_name_variants() {
        assert!(is_buy_bazaar_order_name("BUY ENCHANTED DIAMOND"));
        assert!(is_buy_bazaar_order_name("Buy Order: ENCHANTED DIAMOND"));
        assert!(!is_buy_bazaar_order_name("SELL ENCHANTED DIAMOND"));
        assert!(!is_buy_bazaar_order_name("Sell Offer: ENCHANTED DIAMOND"));
    }

    #[test]
    fn test_is_order_claimable_from_lore_fully_filled() {
        let lore = vec![
            "Buy Order".to_string(),
            "Order amount: 64x".to_string(),
            "Filled: 64/64 100%!".to_string(),
            "Price per unit: 1,958.0 coins".to_string(),
            "You have 64 items to claim!".to_string(),
            "Click to claim!".to_string(),
        ];
        assert!(is_order_claimable_from_lore(&lore));
    }

    #[test]
    fn test_is_order_claimable_from_lore_open_order() {
        let lore = vec![
            "Buy Order".to_string(),
            "Order amount: 64x".to_string(),
            "Filled: 0/64 0%".to_string(),
            "Price per unit: 1,000.0 coins".to_string(),
        ];
        assert!(!is_order_claimable_from_lore(&lore));
    }

    #[test]
    fn test_is_order_claimable_from_lore_partially_filled() {
        let lore = vec![
            "Buy Order".to_string(),
            "Order amount: 64x".to_string(),
            "Filled: 32/64 50%".to_string(),
            "You have 32 items to claim!".to_string(),
        ];
        assert!(is_order_claimable_from_lore(&lore));
    }

    #[test]
    fn test_is_order_claimable_from_lore_with_color_codes() {
        let lore = vec![
            "§7Buy Order".to_string(),
            "§7Filled: §a64/64 §6100%!".to_string(),
            "§aClick to claim!".to_string(),
        ];
        assert!(is_order_claimable_from_lore(&lore));
    }

    #[test]
    fn test_is_order_claimable_from_lore_empty() {
        let lore: Vec<String> = vec![];
        assert!(!is_order_claimable_from_lore(&lore));
    }

    #[test]
    fn test_parse_filled_amount_fully_filled() {
        let lore = vec!["Buy Order".to_string(), "Filled: 64/64 100%!".to_string()];
        assert_eq!(parse_filled_amount_from_lore(&lore), Some((64, 64)));
    }

    #[test]
    fn test_parse_filled_amount_partially_filled() {
        let lore = vec![
            "Buy Order".to_string(),
            "Order amount: 64x".to_string(),
            "Filled: 1/4 25%".to_string(),
            "You have 1 items to claim!".to_string(),
        ];
        assert_eq!(parse_filled_amount_from_lore(&lore), Some((1, 4)));
    }

    #[test]
    fn test_parse_filled_amount_with_color_codes() {
        let lore = vec![
            "§7Buy Order".to_string(),
            "§7Filled: §a32/64 §650%".to_string(),
        ];
        assert_eq!(parse_filled_amount_from_lore(&lore), Some((32, 64)));
    }

    #[test]
    fn test_parse_filled_amount_zero() {
        let lore = vec!["Filled: 0/64 0%".to_string()];
        assert_eq!(parse_filled_amount_from_lore(&lore), Some((0, 64)));
    }

    #[test]
    fn test_parse_filled_amount_no_filled_line() {
        let lore = vec![
            "Buy Order".to_string(),
            "Price per unit: 1,000.0 coins".to_string(),
        ];
        assert_eq!(parse_filled_amount_from_lore(&lore), None);
    }

    #[test]
    fn test_parse_filled_amount_large_numbers() {
        let lore = vec!["Filled: 1,280/2,560 50%".to_string()];
        assert_eq!(parse_filled_amount_from_lore(&lore), Some((1280, 2560)));
    }

    #[test]
    fn test_parse_bazaar_order_identity_from_name_variants() {
        assert_eq!(
            parse_bazaar_order_identity_from_name("BUY Enchanted Diamond"),
            Some((true, "enchanted diamond".to_string()))
        );
        assert_eq!(
            parse_bazaar_order_identity_from_name("Sell Offer: Hyper Catalyst"),
            Some((false, "hyper catalyst".to_string()))
        );
        assert_eq!(parse_bazaar_order_identity_from_name("Buy Order"), None);
    }

    #[test]
    fn test_parse_bazaar_order_identity_from_lore() {
        let lore = vec![
            "Buy Order".to_string(),
            "Product: Enchanted Diamond".to_string(),
            "Amount: 1,024".to_string(),
        ];
        assert_eq!(
            parse_bazaar_order_identity("Buy Order", &lore),
            Some((true, "enchanted diamond".to_string()))
        );
    }

    #[test]
    fn test_should_treat_as_bazaar_order_slot_with_lore_identity_only() {
        let lore = vec![
            "§7Status: §aOpen".to_string(),
            "§7Sell Offer".to_string(),
            "§7Product: Booster Cookie".to_string(),
        ];
        let identity = parse_bazaar_order_identity("Booster Cookie", &lore);
        assert!(should_treat_as_bazaar_order_slot(
            "Booster Cookie",
            identity.as_ref()
        ));
    }

    #[test]
    fn test_should_treat_as_bazaar_order_slot_variants() {
        let lore_only = vec![
            "Status: Open".to_string(),
            "Buy Order".to_string(),
            "Product: Enchanted Diamond".to_string(),
        ];
        let lore_identity = parse_bazaar_order_identity("Enchanted Diamond", &lore_only);
        assert!(should_treat_as_bazaar_order_slot(
            "Enchanted Diamond",
            lore_identity.as_ref()
        ));
        assert!(should_treat_as_bazaar_order_slot(
            "Buy Order: Enchanted Diamond",
            None
        ));
        assert!(!should_treat_as_bazaar_order_slot("Booster Cookie", None));
    }

    #[test]
    fn test_lore_contains_phrase_case_insensitive() {
        let lore = vec![
            "§7Click to Cancel Order".to_string(),
            "§7Status: §aOpen".to_string(),
        ];
        assert!(lore_contains_phrase(&lore, "click to cancel"));
        assert!(lore_contains_phrase(&lore, "CANCEL ORDER"));
        assert!(!lore_contains_phrase(&lore, "collect"));
    }

    #[test]
    fn test_bazaar_order_placed_log_roundtrip() {
        let item_name = format!(
            "unit_test_item_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        log_bazaar_order_placed(true, &item_name, 5_000_000.0);
        let last = last_logged_order_timestamp(true, &item_name);
        assert!(
            last.is_some(),
            "placed order should be present in bazaar_orders.log"
        );
    }

    #[test]
    fn test_is_order_below_min_cancel_age_none_identity() {
        // Unknown identity → cannot determine age → not too young
        assert!(!is_order_below_min_cancel_age(&None));
    }

    #[test]
    fn test_is_order_below_min_cancel_age_no_log_entry() {
        // Order with no log entry → cannot determine age → not too young
        let identity = Some((true, "nonexistent_item_xyz_9999".to_string()));
        assert!(!is_order_below_min_cancel_age(&identity));
    }

    #[test]
    fn test_is_order_below_min_cancel_age_recently_placed() {
        // Log an order just now — it should be below the min cancel age
        let item_name = format!(
            "unit_test_young_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        log_bazaar_order_placed(true, &item_name, 1_000_000.0);
        let identity = Some((true, item_name));
        assert!(
            is_order_below_min_cancel_age(&identity),
            "just-placed order should be below min cancel age"
        );
    }

    #[test]
    fn test_extract_item_nbt_components_with_map_component() {
        let item = ItemStack::from(ItemKind::Map).with_component(MapId { id: 123 });
        let item_data = item.as_present().expect("map item should be present");

        let nbt = extract_item_nbt_components(item_data);
        assert!(nbt.get("minecraft:map_id").is_some());
    }

    #[test]
    fn test_extract_item_nbt_components_with_empty_patch() {
        let item = ItemStackData::from(ItemKind::Stone);
        let nbt = extract_item_nbt_components(&item);
        assert!(nbt.is_null());
    }

    #[test]
    fn test_extract_item_nbt_components_suppresses_expected_serialization_warning() {
        let mut tuple_keys = std::collections::HashMap::new();
        tuple_keys.insert((1_i32, 2_i32), "value");
        let err = serde_json::to_value(tuple_keys).expect_err("tuple map keys should fail in JSON");
        assert!(
            should_suppress_component_patch_serialization_warning(&err),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_cookie_step_enum_has_consuming_cookie() {
        // Verify the ConsumingCookie step exists and is distinct from other steps
        let step = CookieStep::ConsumingCookie;
        assert_ne!(step, CookieStep::Initial);
        assert_ne!(step, CookieStep::ItemDetail);
        assert_ne!(step, CookieStep::BuyConfirm);
        assert_ne!(step, CookieStep::WaitingForCookie);
    }

    #[test]
    fn test_cookie_step_waiting_for_cookie_is_distinct() {
        // WaitingForCookie must be distinct from all other steps so the atomic
        // check-and-advance in BuyConfirm and ConsumingCookie works correctly.
        let step = CookieStep::WaitingForCookie;
        assert_ne!(step, CookieStep::Initial);
        assert_ne!(step, CookieStep::ItemDetail);
        assert_ne!(step, CookieStep::BuyConfirm);
        assert_ne!(step, CookieStep::ConsumingCookie);
    }

    #[test]
    fn test_inventory_item_name_uses_minecraft_prefix() {
        // Verify that ItemKind::to_string() produces minecraft: prefixed names
        let kind = ItemKind::PlayerHead;
        let name = kind.to_string();
        assert!(
            name.starts_with("minecraft:"),
            "Expected minecraft: prefix, got: {}",
            name
        );
        assert_eq!(name, "minecraft:player_head");
    }

    #[test]
    fn test_inventory_item_name_stone() {
        let kind = ItemKind::Stone;
        let name = kind.to_string();
        assert_eq!(name, "minecraft:stone");
    }

    #[test]
    fn test_coop_sale_filtering_our_listing() {
        // Simulate tracking an active listing
        let listings: std::collections::HashSet<String> = {
            let mut set = std::collections::HashSet::new();
            set.insert("gemstone fuel tank".to_string());
            set
        };

        let msg = "[Auction] SomePlayer bought Gemstone Fuel Tank for 45,000,000 coins!";
        let result = parse_sold_message(msg);
        assert!(result.is_some());
        let (_, item_name, _) = result.unwrap();
        let item_key =
            crate::bot::handlers::BotEventHandlers::remove_color_codes(&item_name).to_lowercase();
        assert!(
            listings.contains(&item_key),
            "Our listing should be detected"
        );
    }

    #[test]
    fn test_coop_sale_filtering_not_our_listing() {
        // Simulate tracking active listings (we didn't list "Golden Pickaxe")
        let listings: std::collections::HashSet<String> = {
            let mut set = std::collections::HashSet::new();
            set.insert("gemstone fuel tank".to_string());
            set
        };

        let msg = "[Auction] OtherPlayer bought Golden Pickaxe for 1,000,000 coins!";
        let result = parse_sold_message(msg);
        assert!(result.is_some());
        let (_, item_name, _) = result.unwrap();
        let item_key =
            crate::bot::handlers::BotEventHandlers::remove_color_codes(&item_name).to_lowercase();
        assert!(
            !listings.contains(&item_key),
            "Coop member's listing should not match"
        );
    }

    #[test]
    fn test_parse_cookie_duration_various_formats() {
        // Test various duration formats
        assert_eq!(
            parse_cookie_duration_secs("Duration: 3d 5h"),
            3 * 86400 + 5 * 3600
        );
        assert_eq!(
            parse_cookie_duration_secs("Duration: 23h 45m"),
            23 * 3600 + 45 * 60
        );
        assert_eq!(
            parse_cookie_duration_secs("Duration: 1h 30m"),
            3600 + 30 * 60
        );
        assert_eq!(parse_cookie_duration_secs("Duration: 0d 0h 0m"), 0);
    }

    #[test]
    fn profile_status_message_starts_skyblock_workflow() {
        assert!(is_skyblock_join_message(
            "You are playing on profile: Apple"
        ));
        assert!(is_skyblock_join_message("you are playing on profile: Pear"));
        assert!(is_skyblock_join_message("Welcome to Hypixel SkyBlock"));
        assert!(!is_skyblock_join_message("You are playing SkyBlock"));
    }

    #[test]
    fn test_extract_serializable_components_empty() {
        use azalea::registry::builtin::ItemKind;
        use azalea_inventory::ItemStackData;
        // An item with no extra components should return an empty map
        let item_data = ItemStackData::from(ItemKind::Stone);
        let result = extract_serializable_components(&item_data);
        assert!(
            result.is_empty(),
            "Stone with no components should have empty serializable components"
        );
    }

    #[test]
    fn test_extract_serializable_components_with_map_id() {
        use azalea::registry::builtin::ItemKind;
        use azalea_inventory::{components::MapId, ItemStack};
        // An item with MapId only — no custom_data, custom_name, lore, profile, tooltip_display
        // should return an empty map (since we only extract those 5 specific components).
        let item = ItemStack::from(ItemKind::Map).with_component(MapId { id: 42 });
        let item_data = item.as_present().expect("map item should be present");
        let result = extract_serializable_components(item_data);
        // MapId is not in our extraction list; result should be empty
        assert!(!result.contains_key("minecraft:custom_data"));
        assert!(!result.contains_key("minecraft:custom_name"));
        assert!(!result.contains_key("minecraft:lore"));
        assert!(!result.contains_key("minecraft:profile"));
        assert!(!result.contains_key("minecraft:tooltip_display"));
    }

    #[test]
    fn test_resolve_pet_tag_mammoth() {
        let nbt = serde_json::json!({
            "minecraft:custom_data": {
                "id": "PET",
                "petInfo": "{\"type\":\"MAMMOTH\",\"active\":false,\"exp\":3.82685830919321E7,\"tier\":\"LEGENDARY\"}"
            }
        });
        assert_eq!(resolve_pet_tag("PET", &nbt), "PET_MAMMOTH");
    }

    #[test]
    fn test_resolve_pet_tag_nested_nbt() {
        let nbt = serde_json::json!({
            "minecraft:custom_data": {
                "nbt": {
                    "ExtraAttributes": {
                        "id": "PET",
                        "petInfo": "{\"type\":\"PHOENIX\",\"tier\":\"LEGENDARY\"}"
                    }
                }
            }
        });
        assert_eq!(resolve_pet_tag("PET", &nbt), "PET_PHOENIX");
    }

    #[test]
    fn test_resolve_pet_tag_non_pet_unchanged() {
        let nbt = serde_json::json!({
            "minecraft:custom_data": {
                "id": "ASPECT_OF_THE_END"
            }
        });
        assert_eq!(
            resolve_pet_tag("ASPECT_OF_THE_END", &nbt),
            "ASPECT_OF_THE_END"
        );
    }

    #[test]
    fn test_resolve_pet_tag_no_pet_info_falls_back() {
        let nbt = serde_json::json!({
            "minecraft:custom_data": {
                "id": "PET"
            }
        });
        // No petInfo available — falls back to "PET"
        assert_eq!(resolve_pet_tag("PET", &nbt), "PET");
    }

    // ---- normalize_for_matching tests ----

    #[test]
    fn test_normalize_strips_hyphens_and_lowercases() {
        assert_eq!(normalize_for_matching("Turbo-Wheat V"), "turbo wheat v");
    }

    #[test]
    fn test_normalize_strips_underscores() {
        assert_eq!(normalize_for_matching("TURBO_WHEAT_V"), "turbo wheat v");
    }

    #[test]
    fn test_normalize_collapses_whitespace() {
        assert_eq!(
            normalize_for_matching("  turbo   wheat   v  "),
            "turbo wheat v"
        );
    }

    #[test]
    fn test_normalize_strips_mc_color_codes() {
        assert_eq!(normalize_for_matching("§aTurbo-Wheat §eV"), "turbo wheat v");
    }

    #[test]
    fn test_normalize_strips_decorative_symbols() {
        assert_eq!(normalize_for_matching("✪ Turbo-Wheat V ☘"), "turbo wheat v");
    }

    #[test]
    fn test_normalize_plain_button_name_unchanged() {
        assert_eq!(normalize_for_matching("Custom Amount"), "custom amount");
    }

    // ---- find_slot_by_name tests ----

    /// Helper: build a minimal `ItemStack` whose display name is `display_name`.
    fn make_named_item(display_name: &str) -> ItemStack {
        use azalea_chat::{text_component::TextComponent, FormattedText};
        use azalea_inventory::components::CustomName;
        let cn = CustomName {
            name: FormattedText::Text(TextComponent::new(display_name.to_string())),
        };
        ItemStack::from(ItemKind::Paper).with_component(cn)
    }

    #[test]
    fn test_find_slot_exact_contains() {
        let slots = vec![
            ItemStack::Empty,
            make_named_item("Turbo-Wheat V"),
            ItemStack::Empty,
        ];
        // Exact contains: "Turbo-Wheat V" contains "Turbo-Wheat V"
        assert_eq!(find_slot_by_name(&slots, "Turbo-Wheat V"), Some(1));
    }

    #[test]
    fn test_find_slot_normalized_hyphen_vs_space() {
        let slots = vec![
            ItemStack::Empty,
            make_named_item("Turbo-Wheat V"),
            ItemStack::Empty,
        ];
        // "turbo wheat v" should match "Turbo-Wheat V" via normalized phase
        assert_eq!(find_slot_by_name(&slots, "turbo wheat v"), Some(1));
    }

    #[test]
    fn test_find_slot_case_insensitive() {
        let slots = vec![make_named_item("Create Buy Order")];
        assert_eq!(find_slot_by_name(&slots, "create buy order"), Some(0));
    }

    #[test]
    fn test_find_slot_token_matching() {
        let slots = vec![ItemStack::Empty, make_named_item("Turbo-Wheat Hoe V")];
        // Token matching: "turbo", "wheat", "v" all in "turbo wheat hoe v"
        assert_eq!(find_slot_by_name(&slots, "turbo wheat v"), Some(1));
    }

    #[test]
    fn test_find_slot_no_match() {
        let slots = vec![make_named_item("Enchanted Bread"), make_named_item("Wheat")];
        assert_eq!(find_slot_by_name(&slots, "turbo wheat v"), None);
    }

    #[test]
    fn visit_entry_is_found_by_name_not_fixed_slot() {
        // Co-op / multi-island visit windows can put the entry elsewhere.
        let slots = vec![
            ItemStack::Empty,
            ItemStack::Empty,
            ItemStack::Empty,
            make_named_item("Visit Garden"),
            make_named_item("Visit player's co-op island"),
        ];
        assert_eq!(visit_island_slot_from_slots(&slots), Some(4));
        let slots = vec![ItemStack::Empty, make_named_item("Visit player island")];
        assert_eq!(visit_island_slot_from_slots(&slots), Some(1));
        let slots = vec![make_named_item("Some other button")];
        assert_eq!(visit_island_slot_from_slots(&slots), None);
    }

    #[test]
    fn auction_lore_respects_coop_extra_slots() {
        let lore = |lines: &[&str]| {
            lines
                .iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
        };
        assert!(!auction_lore_at_limit(&lore(&[
            "Page 1/1",
            "§e14/17 auctions"
        ])));
        assert!(!auction_lore_at_limit(&lore(&[
            "Active Auctions: 14",
            "Bid Limit: 10",
            "Auction Limit: 17"
        ])));
        assert!(auction_lore_at_limit(&lore(&["17/17"])));
        // Co-op cap 17, 14 used: extra slots still free -> not at limit.
        assert!(!auction_lore_at_limit(&lore(&[
            "You have 14/17 auctions.",
            "Click to create a new auction!",
        ])));
        // Same 17-slot profile once full -> at limit.
        assert!(auction_lore_at_limit(&lore(&["You have 17/17 auctions."])));
        // Separate count / cap lines (with the word limit, which used to false-positive).
        assert!(!auction_lore_at_limit(&lore(&[
            "Auctions: 14",
            "Auction Limit: 17",
            "Click to create!",
        ])));
        assert!(auction_lore_at_limit(&lore(&[
            "Auctions: 17",
            "Auction Limit: 17",
        ])));
        // Prose form with co-op cap.
        assert!(!auction_lore_at_limit(&lore(&[
            "You have 14 out of 17 auctions.",
        ])));
        assert!(!auction_lore_at_limit(&lore(&[
            "Maximum number of auctions: 17",
            "Click to create!"
        ])));
        assert!(auction_lore_at_limit(&lore(&[
            "You have reached the maximum",
            "number of auctions!"
        ])));
        // Explicit at-cap phrase without counts.
        assert!(auction_lore_at_limit(&lore(&[
            "You have reached the maximum number of auctions!",
        ])));
        // Unrelated "limit" text must not latch the at-limit flag.
        assert!(!auction_lore_at_limit(&lore(&[
            "Per-Item Bid Limit: 50B coins",
            "You can create up to 17 auctions.",
        ])));
    }

    #[test]
    fn auction_limit_chat_detection() {
        assert!(!is_auction_limit_chat_message(
            "Bob: You reached your auction limit!"
        ));
        assert!(!is_auction_limit_chat_message(
            "You reached the maximum bid on this auction!"
        ));
        assert!(is_auction_limit_chat_message(
            "You have reached your auction limit!"
        ));
        assert!(is_auction_limit_chat_message(
            "You have reached the maximum number of auctions!"
        ));
        assert!(is_auction_limit_chat_message(
            "You reached your maximum of 14 auctions!"
        ));
        assert!(!is_auction_limit_chat_message(
            "You purchased a Hyperion for 600,000,000 coins!"
        ));
    }

    #[test]
    fn test_format_price_for_sign_whole_number() {
        // Whole-number prices: integers with comma separators, no ".0" suffix.
        assert_eq!(format_price_for_sign(7500000.0), "7,500,000");
        assert_eq!(format_price_for_sign(100.0), "100");
        assert_eq!(format_price_for_sign(8.0), "8");
        assert_eq!(format_price_for_sign(1662.0), "1,662");
        assert_eq!(format_price_for_sign(60000000.0), "60,000,000");
        assert_eq!(format_price_for_sign(50000002.0), "50,000,002");
    }

    #[test]
    fn test_format_price_for_sign_with_decimal() {
        // Fractional prices: comma-separated integer part with one decimal digit.
        assert_eq!(format_price_for_sign(60000000.2), "60,000,000.2");
        assert_eq!(format_price_for_sign(1234567.9), "1,234,567.9");
        assert_eq!(format_price_for_sign(100.5), "100.5");
        assert_eq!(format_price_for_sign(50000000.1), "50,000,000.1");
        assert_eq!(format_price_for_sign(91238937.4), "91,238,937.4");
    }

    #[test]
    fn test_format_price_for_sign_rounds_to_one_decimal() {
        // Prices with >1 decimal are rounded to nearest 0.1.
        assert_eq!(format_price_for_sign(1234567.89), "1,234,567.9");
        assert_eq!(format_price_for_sign(1234567.84), "1,234,567.8");
        // 1234567.06 * 10 = 12345670.6 → rounds to 12345671 → frac_digit = 1
        assert_eq!(format_price_for_sign(1234567.06), "1,234,567.1");
    }

    #[test]
    fn test_inventory_matching_item_count_requires_increase() {
        let before = r#"{"slots":[{"displayName":"§9Enchanted Diamond","count":2,"slot":9}]}"#;
        let after = r#"{"slots":[{"displayName":"§9Enchanted Diamond","count":5,"slot":9}]}"#;
        assert_eq!(
            inventory_matching_item_count(before, "Enchanted Diamond"),
            2
        );
        assert_eq!(inventory_matching_item_count(after, "Enchanted Diamond"), 5);
        assert_eq!(inventory_matching_item_count(before, "Diamond Sword"), 0);
    }

    #[test]
    fn test_pending_purchase_names_match_tolerates_colors_and_reforge() {
        assert!(pending_purchase_names_match(
            "§6Heroic Hyperion",
            "Heroic Hyperion"
        ));
        assert!(pending_purchase_names_match("Hyperion", "Heroic Hyperion"));
        assert!(!pending_purchase_names_match("Hyperion", "Terminator"));
    }

    #[tokio::test]
    async fn test_game_view_cache_reports_closed_window_and_live_state() {
        let client = BotClient::new();
        client
            .handlers
            .handle_window_open(61, "Generic9x5", "Manage Auctions")
            .await;
        *client.cached_window_json.write() = Some(
            serde_json::json!({
                "open": true,
                "botState": "ClaimingSold",
                "windowId": 61,
                "title": "Manage Auctions",
                "slots": [{"slot": 10}],
            })
            .to_string(),
        );
        *client.state.write() = BotState::Idle;
        client.handlers.clear_window_tracking();

        let parsed: serde_json::Value =
            serde_json::from_str(client.get_cached_window_json().as_deref().unwrap()).unwrap();
        assert_eq!(parsed["open"], false);
        assert_eq!(parsed["title"], serde_json::Value::Null);
        assert_eq!(parsed["botState"], "Idle");

        // Even a cached open window must show the live state, not the state
        // from when the snapshot was taken.
        client
            .handlers
            .handle_window_open(62, "Generic9x5", "Manage Auctions")
            .await;
        *client.state.write() = BotState::Idle;
        *client.cached_window_json.write() = Some(
            serde_json::json!({
                "open": true,
                "botState": "ClaimingSold",
                "windowId": 62,
                "title": "Manage Auctions",
                "slots": [],
            })
            .to_string(),
        );
        let parsed: serde_json::Value =
            serde_json::from_str(client.get_cached_window_json().as_deref().unwrap()).unwrap();
        assert_eq!(parsed["open"], true);
        assert_eq!(parsed["botState"], "Idle");
    }
}

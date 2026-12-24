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
use super::human_timing;
use super::sign_text;
use super::vanilla_stack;
use crate::state::CommandQueue;
use crate::types::{BotState, QueuedCommand};
use crate::websocket::CoflWebSocket;

mod item_text;
use item_text::*;

/// Scoreboard scores shared between BotClient and BotClientState:
/// objective_name -> (owner -> (display_text, score))
type ScoreboardScores = Arc<RwLock<HashMap<String, HashMap<String, (String, u32)>>>>;
/// Team data for scoreboard rendering: team_name -> (prefix, suffix, members)
type ScoreboardTeams = Arc<RwLock<HashMap<String, (String, String, Vec<String>)>>>;
/// Context of the bazaar order currently being managed by the startup workflow:
/// (is_buy_order, item_tag, order_identity, filled_amount)
type ManagingOrderContext =
    Arc<RwLock<Option<(bool, String, Option<(bool, String)>, Option<u64>)>>>;

/// Connection wait duration (seconds) - time to wait for bot connection to establish
const CONNECTION_WAIT_SECONDS: u64 = 2;

/// Delay after spawning in lobby before sending /play sb command
const LOBBY_COMMAND_DELAY_SECS: u64 = 3;

/// Delay after detecting SkyBlock join before teleporting to island
const ISLAND_TELEPORT_DELAY_SECS: u64 = 2;

/// Wait time for island teleport to complete
const TELEPORT_COMPLETION_WAIT_SECS: u64 = 3;

/// Slot of the "Visit player island" ender-eye in the `/visit <player>` GUI.
/// Confirmed from a SlotLogger trace: `Slot: 11 | Item: Visit player island`.
const VISIT_ISLAND_SLOT: i16 = 11;

/// How long to wait for the `/visit` GUI to open before clicking slot 11.
const VISIT_GUI_OPEN_WAIT_MS: u64 = 1500;

/// Send the bot to its "home" island. When `visitfriend` is active this is the
/// configured friend's island — `/visit <friend>` then a click on the
/// "Visit player island" ender-eye (slot 11). Otherwise it is the bot's own
/// island via `/is`. Returns once the navigation input has been sent; the caller
/// waits for the teleport to complete. A friend that has guest visits disabled
/// answers the slot-11 click with a chat line that `main.rs` turns into a
/// session fallback to `/is` (see `crate::visitfriend`).
async fn go_to_island(bot: &Client, last_window_id: &Arc<RwLock<u8>>) {
    match crate::visitfriend::active_friend() {
        Some(friend) => {
            info!(
                "[VisitFriend] Heading to {}'s island via /visit + slot {}",
                friend, VISIT_ISLAND_SLOT
            );
            crate::visitfriend::note_attempt();
            // Clear the window id first so a slow/failed `/visit` (no GUI) is
            // detected reliably below instead of clicking into a stale window.
            *last_window_id.write() = 0;
            send_chat_command(bot, &format!("/visit {}", friend));
            // Wait for the visit GUI to open, then click the ender-eye. The GUI
            // is a normal container, so `last_window_id` is updated to its id by
            // the OpenScreen handler by the time this fires.
            tokio::time::sleep(tokio::time::Duration::from_millis(VISIT_GUI_OPEN_WAIT_MS)).await;
            let wid = *last_window_id.read();
            if wid > 0 {
                click_window_slot(bot, last_window_id, wid, VISIT_ISLAND_SLOT).await;
            } else {
                warn!("[VisitFriend] Visit GUI never opened — falling back to /is this time");
                send_chat_command(bot, "/is");
            }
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
/// Id of the window that was open when the latest /viewauction went out; its
/// close packet can arrive after the new purchaseAt is stored. -1 when unset.
static STALE_CLOSE_WINDOW_ID: AtomicI32 = AtomicI32::new(-1);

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
/// How long to wait for the bazaar item page after clicking a search result
/// before clicking it once more (Hypixel sometimes ignores the first click).
const BAZAAR_ITEM_RECLICK_MS: u64 = 1000;

/// Item UUIDs Hypixel refused with "You cannot auction this item!" (soulbound,
/// untradeable, ...). COFL keeps re-sending createAuction for them every ~20 s,
/// and each attempt blocks the command queue for ~9 s, so they are skipped for
/// the rest of this process. In memory only: a restart retries them once.
static UNAUCTIONABLE_ITEM_IDS: once_cell::sync::Lazy<
    parking_lot::Mutex<std::collections::HashSet<String>>,
> = once_cell::sync::Lazy::new(Default::default);

/// Chat lines that mean the listing being set up must not go on: the item can't
/// be auctioned at all, or not at our price (Hypixel then fills in its own cap).
fn refuses_listing(clean_message: &str) -> bool {
    clean_message.starts_with("You cannot auction this item")
        || clean_message.starts_with("You may only auction ")
}

/// Remember that Hypixel refused to auction this item UUID.
pub fn mark_unauctionable(item_id: &str) -> bool {
    UNAUCTIONABLE_ITEM_IDS.lock().insert(item_id.to_string())
}

/// Item UUIDs whose listing once showed another price than ours.
static WRONG_PRICE_ITEM_IDS: once_cell::sync::Lazy<
    parking_lot::Mutex<std::collections::HashSet<String>>,
> = once_cell::sync::Lazy::new(Default::default);

/// A listing of this item was stopped over a wrong price: the first time it may
/// be tried again (a slow window), the second time it is skipped like a refused
/// item. True when it is skipped from now on.
fn note_wrong_price(item_id: &str) -> bool {
    let first = WRONG_PRICE_ITEM_IDS.lock().insert(item_id.to_string());
    if !first {
        mark_unauctionable(item_id);
    }
    !first
}

/// True when Hypixel already refused to auction this item UUID.
pub fn is_unauctionable(item_id: &str) -> bool {
    UNAUCTIONABLE_ITEM_IDS.lock().contains(item_id)
}

/// How long after a sell offer is set up an identical sell request is treated as
/// a duplicate. COFL decides what to sell from the inventory snapshot, which is
/// uploaded about once a minute, so for up to ~80 s after the items went into
/// escrow it keeps recommending the same sell. Each such attempt opened the
/// bazaar, clicked "Create Sell Offer" with nothing to sell and blocked the queue
/// for the 5 s GUI watchdog.
const DUPLICATE_SELL_WINDOW: std::time::Duration = std::time::Duration::from_secs(120);

/// (amount, set up at) of sell offers placed recently, keyed by `sell_offer_key`.
static RECENT_SELL_OFFERS: once_cell::sync::Lazy<
    parking_lot::Mutex<HashMap<String, (u64, std::time::Instant)>>,
> = once_cell::sync::Lazy::new(Default::default);

/// Comparable item name: colour codes and the private-use icon glyph COFL
/// prefixes to some names (e.g. "\u{e003} Fine Sapphire Gemstone") removed.
fn sell_offer_key(item_name: &str) -> String {
    remove_mc_colors(item_name)
        .chars()
        .filter(|c| !('\u{e000}'..='\u{f8ff}').contains(c))
        .collect::<String>()
        .trim()
        .to_lowercase()
}

/// Items put up for sale with no refund or claim of that item since: the
/// inventory may hold nothing left to sell.
static LISTED_SINCE_RETURN: once_cell::sync::Lazy<
    parking_lot::Mutex<std::collections::HashSet<String>>,
> = once_cell::sync::Lazy::new(Default::default);

/// Our live sell offer for an item (price, placement time, relists of the lot,
/// lowest COFL recommendation since). Kept in `crate::bazaar_pricing`'s book,
/// which is saved next to the executable: every rest break restarts the
/// process, and without the record the first visits after login age-cancelled
/// offers that still held the best price.
type SellPrices = crate::bazaar_pricing::SellOffer;

fn unix_now() -> u64 {
    chrono::Utc::now().timestamp().max(0) as u64
}

/// Record a sell offer that Hypixel accepted.
fn note_sell_offer_placed(item_name: &str, amount: u64, price_per_unit: f64) {
    RECENT_SELL_OFFERS.lock().insert(
        sell_offer_key(item_name),
        (amount, std::time::Instant::now()),
    );
    LISTED_SINCE_RETURN.lock().insert(sell_offer_key(item_name));
    let key = sell_offer_key(item_name);
    let now = unix_now();
    let relists =
        crate::bazaar_pricing::with_sell_book(|b| (b.placed(&key, price_per_unit, now), true));
    if relists > 0 {
        info!(
            "[BazaarPricing] Sell offer {} @ {:.1} is relist #{} of this lot",
            item_name, price_per_unit, relists
        );
    }
}

/// Record a COFL sell recommendation, whether or not it is acted on. Only a
/// recommendation at least 0.5% under our live offer counts as a market move
/// (`bazaar_pricing::sell_relist`). Not saved to disk here (this runs on the
/// websocket loop); the next placement or cancel saves it.
pub fn note_sell_recommendation(item_name: &str, price_per_unit: f64) {
    let key = sell_offer_key(item_name);
    crate::bazaar_pricing::with_sell_book(|b| {
        b.recommended(&key, price_per_unit);
        ((), false)
    });
}

/// Our sell offer for this item was cancelled and its items refunded: the
/// next offer for it is a relist of the same lot.
fn note_sell_offer_cancelled(item_name: &str) {
    let key = sell_offer_key(item_name);
    let now = unix_now();
    crate::bazaar_pricing::with_sell_book(|b| ((), b.cancelled(&key, now)));
}

/// Our sell offer for this item filled and was claimed in full.
fn forget_sell_offer(item_name: &str) {
    let key = sell_offer_key(item_name);
    crate::bazaar_pricing::with_sell_book(|b| ((), b.forget(&key)));
}

/// Item from "[Bazaar] Cancelled! Refunded 28x Fine Sapphire Gemstone from
/// cancelling Sell Offer!", as a `sell_offer_key`.
fn refunded_sell_offer_key(clean_message: &str) -> Option<String> {
    let rest = clean_message.split("Refunded ").nth(1)?;
    let (amount_and_item, _) = rest.split_once(" from cancelling Sell Offer")?;
    let (amount, item) = amount_and_item.split_once("x ")?;
    amount.replace(',', "").trim().parse::<u64>().ok()?;
    let key = sell_offer_key(item);
    (!key.is_empty()).then_some(key)
}

/// The sell offers the orders window shows, as (item, unit price): drops
/// records of offers that are gone and adopts offers we placed (logged in
/// bazaar_orders.log) that have no record yet.
fn sync_sell_offers_with_window(live: &[(String, f64)]) {
    let keyed: Vec<(String, f64)> = live
        .iter()
        .map(|(name, price)| (sell_offer_key(name), *price))
        .collect();
    let names: HashMap<String, &str> = live
        .iter()
        .map(|(name, _)| (sell_offer_key(name), name.as_str()))
        .collect();
    let now = unix_now();
    crate::bazaar_pricing::with_sell_book(|b| {
        let changed = b.sync_with_window(&keyed, now, |key| {
            let name = names.get(key).copied().unwrap_or(key);
            last_logged_order_info(false, name).map(|(ts, _)| ts.max(0) as u64)
        });
        ((), changed)
    });
}

/// The price a sell offer actually goes up at: Coflnet's (or the cleanup's)
/// price, capped one tick under the best offer and raised to the sell floor
/// (`bazaar_pricing::placement_price`). Unknown market or cost: unchanged.
fn sell_offer_price_for(item_name: &str, item_tag: Option<&str>, requested: f64) -> f64 {
    let quote = crate::bazaar_pricing::fresh_quote(item_name, item_tag);
    let ceiling = quote.and_then(|q| crate::bazaar_pricing::market_ceiling(q.best_ask, q.best_bid));
    let floor = crate::bazaar_pricing::sell_floor_now(item_name);
    let price = crate::bazaar_pricing::placement_price(requested, ceiling, floor);
    if (price - requested).abs() > 0.05 {
        let why = if floor.is_some_and(|f| (price - f).abs() < 0.05) {
            "sell floor"
        } else {
            "one tick under the best offer"
        };
        info!(
            "[BazaarPricing] SELL \"{}\" at {:.1} instead of {:.1} ({}; best offer {}, floor {})",
            item_name,
            price,
            requested,
            why,
            quote.map_or("unknown".to_string(), |q| format!("{:.1}", q.best_ask)),
            floor.map_or("none".to_string(), |f| format!("{:.1}", f)),
        );
    }
    price
}

/// Item and price from COFL's "Your sell-order for 64x Enchanted Ink Sac has
/// been undercut by an order of 400x at 15,000.0 per unit (-1,899.9)." Often no
/// lower recommendation follows such a message.
pub fn parse_sell_undercut(message: &str) -> Option<(String, f64)> {
    let text = remove_mc_colors(message);
    let rest = text.split("Your sell-order for ").nth(1)?;
    let (amount_and_item, rest) = rest.split_once(" has been undercut")?;
    let (_, item) = amount_and_item.split_once("x ")?;
    let price = rest
        .split(" at ")
        .nth(1)?
        .split(" per unit")
        .next()?
        .replace(',', "")
        .trim()
        .parse::<f64>()
        .ok()?;
    let item = item.trim();
    (!item.is_empty() && price > 0.0).then(|| (item.to_string(), price))
}

fn sell_prices(item_name: &str) -> Option<SellPrices> {
    crate::bazaar_pricing::sell_offer(&sell_offer_key(item_name))
}

/// Letters and spaces only, for matching an inventory item name against a
/// COFL item name whatever icons either carries.
fn letters_key(name: &str) -> String {
    sell_offer_key(name)
        .chars()
        .filter(|c| c.is_ascii_alphabetic() || *c == ' ')
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A sell request with nothing to sell: the item was already listed since the
/// last refund or claim, and no inventory slot holds it. Hypixel then ignores
/// "Create Sell Offer" and the window sat until the 5 s GUI watchdog. Both must
/// hold, so a partial listing
/// or a stack from elsewhere is still sold.
fn nothing_left_to_sell(item_name: &str, inventory_names: &[String]) -> bool {
    if !LISTED_SINCE_RETURN
        .lock()
        .contains(&sell_offer_key(item_name))
    {
        return false;
    }
    let wanted = letters_key(item_name);
    !wanted.is_empty()
        && !inventory_names
            .iter()
            .any(|name| letters_key(name).contains(&wanted))
}

/// True when the same item and amount were put up for sale moments ago, so the
/// items are in escrow and this request can only fail.
fn is_duplicate_sell(item_name: &str, amount: u64) -> bool {
    let mut recent = RECENT_SELL_OFFERS.lock();
    recent.retain(|_, (_, at)| at.elapsed() < DUPLICATE_SELL_WINDOW);
    recent
        .get(&sell_offer_key(item_name))
        .is_some_and(|(placed_amount, _)| *placed_amount == amount)
}

/// Items of that kind are back in the inventory, so selling them is valid again:
/// a cancelled sell offer ("Cancelled! Refunded 28x Fine Sapphire Gemstone from
/// cancelling Sell Offer!") or a claimed buy order ("[Bazaar] Claimed 4x ...").
fn forget_refunded_sell_offers(clean_message: &str) {
    let refunded = clean_message.contains("Refunded") && clean_message.contains("Sell Offer");
    let claimed = clean_message.contains("[Bazaar] Claimed");
    if !refunded && !claimed {
        return;
    }
    if refunded {
        if let Some(key) = refunded_sell_offer_key(clean_message) {
            let now = unix_now();
            crate::bazaar_pricing::with_sell_book(|b| ((), b.cancelled(&key, now)));
        }
    }
    let message = sell_offer_key(clean_message);
    RECENT_SELL_OFFERS
        .lock()
        .retain(|key, _| !message.contains(key.as_str()));
    LISTED_SINCE_RETURN
        .lock()
        .retain(|key| !message.contains(key.as_str()));
}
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
/// Timeout (seconds) for `wait_for_collect_confirmation` to consider a
/// collect unprocessed.
/// Raised from 5 → 8 to accommodate Hypixel server lag that caused
/// frequent false "not confirmed" warnings and skipped events.
const ORDER_ACTION_CONFIRMATION_TIMEOUT_SECS: u64 = 8;
/// The same for a cancel: the slowest of 443 confirmed ones took 2.7 s.
const ORDER_CANCEL_CONFIRMATION_TIMEOUT_SECS: u64 = 4;
/// Hypixel ignores a cancel click that comes less than about 3 s after the
/// last accepted cancel: no chat line, no window change. [`wait_cancel_cooldown`]
/// adds a pause of about 0.3 s, so cancels are about 3.5 s apart.
const ORDER_CANCEL_COOLDOWN_MS: u64 = 3_200;
/// While order slots are scarce, a partly filled BUY order is claimed only
/// once it is full or has waited this long. Every partial claim is listed on
/// its own, and such extra offers take up order slots.
const PARTIAL_BUY_HOLD: std::time::Duration = std::time::Duration::from_secs(600);
/// Slots are scarce with fewer than this many order slots free (buying stops
/// at 2, see `bazaar_tracker::SELL_RESERVED_SLOTS`).
const PARTIAL_BUY_SCARCE_SLOTS: usize = 5;
/// Partly filled BUY orders waiting to be claimed, "name@price" -> since when.
static PARTIAL_BUYS: Lazy<parking_lot::Mutex<HashMap<String, std::time::Instant>>> =
    Lazy::new(Default::default);

fn partial_buy_key(order_name: &str, unit_price: f64) -> String {
    format!(
        "{}@{:.1}",
        normalize_bazaar_order_text(order_name),
        unit_price
    )
}

/// Which of the partly filled BUY orders in the window, as (slot, key), are
/// left alone for now. Also keeps `waiting` in line with the window.
fn partial_buys_to_hold(
    seen: &[(usize, String)],
    waiting: &mut HashMap<String, std::time::Instant>,
    slots_scarce: bool,
    now: std::time::Instant,
) -> Vec<usize> {
    waiting.retain(|key, _| seen.iter().any(|(_, k)| k == key));
    let mut held = Vec::new();
    for (slot, key) in seen {
        let since = *waiting.entry(key.clone()).or_insert(now);
        if slots_scarce && now.saturating_duration_since(since) < PARTIAL_BUY_HOLD {
            held.push(*slot);
        }
    }
    held
}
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

/// Why Hypixel refused a claim's `/viewauction` or `/ah` with a chat line
/// (no window follows such a reply), or `None` for any other line.
fn claim_refusal(clean_message: &str) -> Option<&'static str> {
    if clean_message.contains("This auction wasn't found!")
        || clean_message.contains("The auction wasn't found!")
    {
        Some("auction not found, already claimed")
    } else if clean_message.contains("This auction has expired!") {
        Some("auction expired, already claimed")
    } else if clean_message.contains("You can't use this when the server is about to restart") {
        Some("server is about to restart")
    } else {
        None
    }
}

/// If `clean_message` refuses the claim in progress, go Idle and return why.
///
/// All locking stays in here on purpose. A `bot_state.read()` written in an
/// `if let` condition lives until the end of the whole if/else chain, so a
/// `write()` in the body waits for its own thread: that froze the entire bot
/// when a claim met an already-collected auction.
fn refuse_claim(bot_state: &RwLock<BotState>, clean_message: &str) -> Option<&'static str> {
    let refusal = claim_refusal(clean_message)?;
    let mut current = bot_state.write();
    if !matches!(
        *current,
        BotState::ClaimingSold | BotState::ClaimingPurchased
    ) {
        return None;
    }
    *current = BotState::Idle;
    Some(refusal)
}

/// Settle time after the sidebar first shows SkyBlock, before the startup
/// workflow is scheduled (it then still waits the island-teleport delay).
const SKYBLOCK_SIDEBAR_SETTLE_MS: (u64, u64) = (1_000, 2_000);

/// The sidebar is SkyBlock's: a purse/piggy line or "Your Island". Neither
/// is on any lobby board, and the sidebar is cleared on every server
/// transfer, so the lobby's board is never taken for SkyBlock's.
fn sidebar_shows_skyblock(lines: &[String]) -> bool {
    lines.iter().any(|line| {
        let clean = remove_mc_colors(line);
        let text = clean
            .trim()
            .trim_start_matches(|c: char| ('\u{E000}'..='\u{F8FF}').contains(&c) || c == '⏣')
            .trim();
        text.starts_with("Purse:") || text.starts_with("Piggy:") || text.contains("Your Island")
    })
}

/// When Hypixel put the bot in Limbo (`mono_ms`, 0 = not there), and whether
/// a server transfer started since (Limbo keeps the old sidebar, the transfer
/// clears it).
static LIMBO_SINCE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LIMBO_LEFT: AtomicBool = AtomicBool::new(false);
/// Commands are not held longer than this, whatever the sidebar says.
const LIMBO_HOLD_MAX_MS: u64 = 10 * 60 * 1_000;

/// Hypixel's own Limbo line. Player chat always starts with a rank or name.
fn is_limbo_message(clean_message: &str) -> bool {
    clean_message
        .trim_start()
        .starts_with("You were spawned in Limbo")
}

/// Whether the Limbo hold that began at `since` ends at `now`.
fn limbo_over(now: u64, since: u64, on_skyblock: bool) -> bool {
    on_skyblock || now.saturating_sub(since) >= LIMBO_HOLD_MAX_MS
}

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
        tokio::time::sleep(jittered_secs(ISLAND_TELEPORT_DELAY_SECS)).await;
        // Go home: friend's island via /visit + slot 11 when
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
    /// ManageOrders has clicked an order and is waiting for the outcome. An AH
    /// buy may interrupt the command only while this is false.
    order_click_in_flight: Arc<AtomicBool>,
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
    },
    /// Item sold on AH
    ItemSold {
        item_name: String,
        price: u64,
        buyer: String,
    },
    /// Bazaar order placed successfully
    BazaarOrderPlaced {
        item_name: String,
        amount: u64,
        price_per_unit: f64,
        is_buy_order: bool,
    },
    /// AH BIN auction listed successfully
    AuctionListed {
        item_name: String,
        starting_bid: u64,
        duration_hours: u64,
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
    },
    /// An auction was cancelled via the web GUI
    AuctionCancelled {
        item_name: String,
        starting_bid: u64,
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
        /// Orders in the window that were waiting to be claimed.
        claimable: usize,
        /// All orders the window showed; `ingame_orders` leaves out one that
        /// was clicked earlier in the same visit.
        shown: usize,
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
        // One cell, shared with the handlers, so a window close clears it. See
        // `BotEventHandlers::last_window_id`.
        let last_window_id = Arc::new(RwLock::new(0u8));

        Self {
            state: Arc::new(RwLock::new(BotState::GracePeriod)),
            action_counter: Arc::new(RwLock::new(1)),
            last_window_id: last_window_id.clone(),
            handlers: Arc::new(BotEventHandlers::with_shared_window_id(last_window_id)),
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
            order_click_in_flight: Arc::new(AtomicBool::new(false)),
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
            cached_window_json: Arc::new(RwLock::new(None)),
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
            order_click_in_flight: self.order_click_in_flight.clone(),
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
            .map_err(|e| anyhow!("Failed to send command to bot: {}", e))?;
        COMMANDS_DISPATCHED.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// How many commands [`Self::send_command`] has handed to the bot task.
    /// Read right after a send, it is that command's sequence number.
    pub fn dispatched_commands(&self) -> u64 {
        COMMANDS_DISPATCHED.load(Ordering::SeqCst)
    }

    /// How long ago the bot task finished `execute_command` for the command
    /// with sequence number `seq`, or `None` while it has not. A GUI flow
    /// carries on after that in the window handlers; a chat line or a skipped
    /// order is done.
    pub fn executed_since(&self, seq: u64) -> Option<std::time::Duration> {
        (COMMANDS_EXECUTED.load(Ordering::SeqCst) >= seq).then(|| {
            std::time::Duration::from_millis(
                mono_ms().saturating_sub(LAST_EXECUTED_AT_MS.load(Ordering::SeqCst)),
            )
        })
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
    pub fn get_cached_window_json(&self) -> Option<String> {
        self.cached_window_json.read().clone()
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

    /// True while ManageOrders is in the middle of claiming or cancelling.
    pub fn is_order_click_in_flight(&self) -> bool {
        self.order_click_in_flight.load(Ordering::Acquire)
    }

    /// Hand a running ManageOrders (any type) over to a waiting AH buy, but
    /// only at a settled point: no Manage Orders click or `/bz` waiting for
    /// its window reaction (bounded by [`ORDER_CLICK_SETTLE_MAX_MS`]). Checked
    /// and switched to Idle under the state lock, so the flow's next click
    /// ([`begin_order_click`]) sees the buy and stops. False when it is not
    /// settled yet (ask again shortly) or the bot is not in ManagingOrders.
    pub fn try_yield_manage_orders(&self) -> bool {
        let mut current = self.state.write();
        if *current != BotState::ManagingOrders {
            return false;
        }
        if !order_click_settled(
            ORDER_CLICK_PENDING.load(Ordering::SeqCst),
            ORDER_CLICK_AT_MS.load(Ordering::SeqCst),
            mono_ms(),
            ORDER_CLICK_WINDOWS.load(Ordering::SeqCst),
            WINDOWS_OPENED.load(Ordering::SeqCst),
        ) {
            return false;
        }
        *current = BotState::Idle;
        drop(current);
        order_click_done();
        info!(
            "Bot state changed: ManagingOrders -> Idle (yielding to an AH buy at a settled point)"
        );
        true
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

    /// Whether the bot sits in Limbo, or in the lobby on its way back: from
    /// Hypixel's "You were spawned in Limbo." until a server transfer brought
    /// the SkyBlock sidebar back (at most [`LIMBO_HOLD_MAX_MS`]).
    pub fn in_limbo(&self) -> bool {
        let since = LIMBO_SINCE_MS.load(Ordering::SeqCst);
        if since == 0 {
            return false;
        }
        let left = LIMBO_LEFT.load(Ordering::SeqCst);
        let on_skyblock = left && sidebar_shows_skyblock(&self.get_scoreboard_lines());
        if limbo_over(mono_ms(), since, on_skyblock) {
            LIMBO_SINCE_MS.store(0, Ordering::SeqCst);
            info!("[Limbo] Over — commands go out again");
            return false;
        }
        true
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
    /// See `BotClient::order_click_in_flight`.
    pub order_click_in_flight: Arc<AtomicBool>,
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
        Self {
            bot_state: Arc::new(RwLock::new(BotState::GracePeriod)),
            handlers: Arc::new(BotEventHandlers::with_shared_window_id(
                last_window_id.clone(),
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
            order_click_in_flight: Arc::new(AtomicBool::new(false)),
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
            manage_orders_deadline: Arc::new(RwLock::new(None)),
            bazaar_flips_paused: Arc::new(AtomicBool::new(false)),
            chat_batch_buffer: Arc::new(RwLock::new(Vec::new())),
            cached_window_json: Arc::new(RwLock::new(None)),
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
    /// The sidebar's lines (team prefix + suffix, else the score text), in
    /// no particular order; empty until a sidebar objective is known.
    fn sidebar_lines(&self) -> Vec<String> {
        let Some(sidebar) = self.sidebar_objective.read().clone() else {
            return Vec::new();
        };
        let scores = self.scoreboard_scores.read();
        let Some(objective) = scores.get(&sidebar) else {
            return Vec::new();
        };
        let teams = self.scoreboard_teams.read();
        objective
            .iter()
            .map(|(owner, (display, _))| {
                teams
                    .values()
                    .find(|(_, _, members)| members.iter().any(|m| m == owner))
                    .map(|(prefix, suffix, _)| format!("{}{}", prefix, suffix))
                    .unwrap_or_else(|| display.clone())
            })
            .collect()
    }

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
            let run = std::panic::AssertUnwindSafe(command_processor(command_bot, command_state));
            if let Err(e) = futures::FutureExt::catch_unwind(run).await {
                error!(
                    "[CommandProcessor] Task panicked: {}",
                    crate::utils::panic_text(&*e)
                );
                drop(e);
                crate::utils::exit_after_panic(std::time::Duration::from_millis(mono_ms())).await;
            }
        });
        let closer_bot = bot.clone();
        let closer_state = state.clone();
        tokio::spawn(async move {
            leftover_window_closer(closer_bot, closer_state).await;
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
                        tokio::time::sleep(jittered_secs(3)).await;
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
                    tokio::time::sleep(jittered_secs(LOBBY_COMMAND_DELAY_SECS)).await;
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
                //
                // The join chat lines don't match, so every login waited the whole
                // timeout although the sidebar
                // shows SkyBlock ("Purse:", "Your Island") ~7 s after spawn. The
                // timer watches the sidebar too and starts after a short settle;
                // the timeout stays as the fallback.
                {
                    let state_timer = state.clone();
                    let bot_timer = bot.clone();
                    tokio::spawn(async move {
                        let started = tokio::time::Instant::now();
                        let timeout = tokio::time::Duration::from_secs(SKYBLOCK_JOIN_TIMEOUT_SECS);
                        let mut via_sidebar = false;
                        while started.elapsed() < timeout {
                            tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
                            if *state_timer.teleported_to_island.read() {
                                return; // chat detection already ran the flow
                            }
                            if sidebar_shows_skyblock(&state_timer.sidebar_lines()) {
                                via_sidebar = true;
                                break;
                            }
                        }
                        if via_sidebar {
                            // Let the join settle, as a player who just loaded in.
                            let settle_ms = rand::Rng::random_range(
                                &mut rand::rng(),
                                SKYBLOCK_SIDEBAR_SETTLE_MS.0..=SKYBLOCK_SIDEBAR_SETTLE_MS.1,
                            );
                            tokio::time::sleep(tokio::time::Duration::from_millis(settle_ms)).await;
                        }
                        if !claim_startup_transition(&state_timer) {
                            return; // chat detection already ran the flow
                        }
                        if via_sidebar {
                            info!(
                                "Detected SkyBlock join (sidebar, {:.1}s after spawn) - teleporting to island...",
                                started.elapsed().as_secs_f64()
                            );
                        } else {
                            info!("Timeout waiting for SkyBlock confirmation - attempting to teleport to island anyway...");
                        }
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

            forget_refunded_sell_offers(&clean_message);

            if is_limbo_message(&clean_message) {
                warn!(
                    "[Limbo] {} — holding commands until SkyBlock is back",
                    clean_message
                );
                LIMBO_LEFT.store(false, Ordering::SeqCst);
                LIMBO_SINCE_MS.store(mono_ms().max(1), Ordering::SeqCst);
            }

            // The refusal's own words, whichever handler below acts on it.
            if is_terminal_purchase_failure_message(&clean_message)
                || claim_refusal(&clean_message).is_some()
            {
                let refused_in = *state.bot_state.read();
                info!(
                    "[AH] Hypixel refused ({:?}): \"{}\"",
                    refused_in, clean_message
                );
            }

            // Claiming a sold auction frees its listing slot. Sales made while
            // the bot was offline never send the "sold" message, so without this
            // the auction-limit flag set at login (active + unclaimed sold = full)
            // stayed true after the claim and every listing was dropped.
            if clean_message.starts_with("You collected") && clean_message.contains("in an auction")
            {
                crate::ah_claims::note_collected();
            }
            if clean_message.starts_with("You collected")
                && clean_message.contains("in an auction")
                && state.auction_at_limit.swap(false, Ordering::Relaxed)
            {
                info!("[Auction] Sold auction claimed — clearing auction-limit flag (slot freed)");
            }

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
                    let _ = state.event_tx.send(BotEvent::ItemPurchased {
                        item_name,
                        price,
                        buy_speed_ms,
                        via_bed,
                        purchased_at_ms,
                    });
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
                    let _ = state.event_tx.send(BotEvent::ChatMessage(format!(
                        "§f[§4BAF§f]: §aAuction bought in {}ms",
                        speed_ms
                    )));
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
                    warn!(
                        "[AH] Terminal purchase failure detected: \"{}\" — closing window {}",
                        clean_message, window_id
                    );
                    if window_id > 0 {
                        send_raw_close(&bot, window_id, &state.handlers);
                    }
                    state
                        .grace_period_spam_active
                        .store(false, Ordering::Relaxed);
                    state.skip_click_sent.store(false, Ordering::Relaxed);
                    reset_bed_skip_before_purchase();
                    *state.purchase_start_time.write() = None;
                    *state.pending_purchase_at_ms.write() = None;
                    state.bed_timing_active.store(false, Ordering::Relaxed);
                    // "You cannot view this auction!" means no booster cookie — alert user
                    if clean_message.contains("You cannot view this auction!") {
                        let _ = state.event_tx.send(BotEvent::NoCookieDetected);
                    }
                }
            } else if let Some(refusal) = refuse_claim(&state.bot_state, &clean_message) {
                // Hypixel answered the claim's /viewauction or /ah with a chat
                // line instead of a window: "auction wasn't found" / "has
                // expired" (it was ALREADY claimed, e.g. via Claim All or the
                // chat CLICK link, or a second claim of the same uuid), or "the
                // server is about to restart". No window comes after such a
                // reply, so going Idle now can't misread a late one; the claim
                // would otherwise hang until the 60 s queue timeout and hold
                // every buy. The claim sweep
                // retries what is still unclaimed.
                info!(
                    "[Claim] Hypixel refused the claim ({}) — going idle",
                    refusal
                );
                let window_id = *state.last_window_id.read();
                if window_id > 0 {
                    send_raw_close(&bot, window_id, &state.handlers);
                }
                state.auction_slot_blocked.store(false, Ordering::Relaxed);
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
                    let ours = !requested.is_empty()
                        && remove_mc_colors(&requested).to_lowercase()
                            == remove_mc_colors(&item).to_lowercase();
                    // Done: Hypixel closes the auction view before this line, so
                    // don't sit out the 2 s "no follow-up window" wait (a flip
                    // waited 1.8 s behind it). With a window still open the wait
                    // stays the way out.
                    if ours && state.handlers.current_window_id().is_none() {
                        let generation = state.command_generation.load(Ordering::SeqCst);
                        if end_flow(&state, BotState::CancellingAuction, generation) {
                            info!("[CancelAuction] Cancel confirmed, going idle");
                        }
                    }
                    let bid = if ours {
                        (*state.cancel_auction_starting_bid.read()).max(0) as u64
                    } else {
                        0
                    };
                    emit_auction_cancelled(&state, item, bid, "chat confirmation");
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
                        *state.claim_sold_uuid.write() = uuid;
                        // An auction sold — a slot is now free; clear the auction-limit flag.
                        if state.auction_at_limit.load(Ordering::Relaxed) {
                            info!("[Auction] Auction sold, clearing auction-limit flag");
                            state.auction_at_limit.store(false, Ordering::Relaxed);
                        }
                        let _ = state.event_tx.send(BotEvent::ItemSold {
                            item_name,
                            price,
                            buyer,
                        });
                    }
                }
            } else if refuses_listing(&clean_message)
                && *state.bot_state.read() == BotState::Selling
            {
                // Hypixel refuses this item outright (soulbound/untradeable) or its price
                // (common items: at most 5x the NPC sell price). Continuing the flow clicks
                // through into a 5 s watchdog timeout, or lists the item at Hypixel's own
                // cap, far under its value.
                // COFL re-requests it forever. Abort now and remember it.
                state.auction_sell_aborted.store(true, Ordering::Relaxed);
                let item = state.auction_item_name.read().clone();
                let item_id = state.auction_item_id.read().clone();
                match item_id.as_deref() {
                    // A bare tag ("RUNE") would block every item of that kind.
                    Some(id) if crate::listing_guard::is_item_uuid(id) => {
                        mark_unauctionable(id);
                        warn!(
                            "[Auction] ABORTING: Hypixel won't auction \"{}\" ({}): \"{}\" — skipping it until restart",
                            item, id, clean_message
                        );
                    }
                    _ => warn!(
                        "[Auction] ABORTING: Hypixel won't auction \"{}\" (no item uuid to remember)",
                        item
                    ),
                }
                let window_id = *state.last_window_id.read();
                if window_id > 0 {
                    send_raw_close(&bot, window_id, &state.handlers);
                }
                *state.bot_state.write() = BotState::Idle;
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
            } else if clean_message.contains("BIN Auction started for") {
                // "BIN Auction started for <item>!" — Hypixel's confirmation that our listing
                // was accepted.  Emit AuctionListed using the context stored in state.
                // This matches TypeScript sellHandler.ts messageListener pattern.
                let item = state.auction_item_name.read().clone();
                let bid = *state.auction_starting_bid.read();
                let dur = *state.auction_duration_hours.read();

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
                        let flow_state = state.clone();
                        let generation = state.command_generation.load(Ordering::SeqCst);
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
                                    end_flow(&flow_state, BotState::Purchasing, generation);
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
                                        end_flow(&flow_state, BotState::Purchasing, generation);
                                        break;
                                    }
                                }
                            }
                            spam_flag.store(false, Ordering::Relaxed);
                        });
                    }
                }
            }

            if clean_message.starts_with("[Bazaar] Cancelled!") {
                ORDER_CANCELLED_AT_MS.store(mono_ms().max(1), Ordering::SeqCst);
                crate::bazaar_cleanup::CANCELS_CONFIRMED.fetch_add(1, Ordering::SeqCst);
            }

            // Detect bazaar order limit ("You reached your maximum of XY Bazaar orders!")
            // and clear it when an order fills ("Claimed ... coins from ...").
            if clean_message.contains("You reached your maximum of")
                && clean_message.contains("Bazaar orders")
            {
                warn!("[Bazaar] Order limit reached — pausing bazaar flips until a slot frees up");
                crate::bazaar_tracker::note_order_limit_message(&clean_message);
                crate::bazaar_sell_hold::note_refused();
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
                    // Before any state is read for this window: a claim guard
                    // that gives up sees either this count or, holding the
                    // state lock, has already made the handlers see Idle.
                    WINDOWS_OPENED.fetch_add(1, Ordering::SeqCst);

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

                ClientboundGamePacket::ContainerClose(close) => {
                    // Clear grace-period spam and bed-timing flags so a new BIN Auction View
                    // can start fresh.
                    state
                        .grace_period_spam_active
                        .store(false, Ordering::Relaxed);
                    // A late close of the window that was open when /viewauction
                    // went out must not wipe the new flip's purchaseAt, or the
                    // bed flip falls back to blind bed spam.
                    if STALE_CLOSE_WINDOW_ID.swap(-1, Ordering::Relaxed) != close.container_id {
                        *state.pending_purchase_at_ms.write() = None;
                    }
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
                        let typing = typing_delay(&text_to_write);
                        let lines = sign_text::update_lines(pos, slot, text_to_write);
                        // Typing takes a moment. Spawned so packet handling is not
                        // held up, and dropped if an AH buy took over meanwhile.
                        let bot = bot.clone();
                        let state = state.clone();
                        let generation = state.command_generation.load(Ordering::SeqCst);
                        tokio::spawn(async move {
                            tokio::time::sleep(typing).await;
                            if *state.bot_state.read() != BotState::Bazaar
                                || state.command_generation.load(Ordering::SeqCst) != generation
                            {
                                debug!("[Bazaar] Sign abandoned: another command took over");
                                return;
                            }
                            info!("[Bazaar] Sign lines sent: {:?}", lines);
                            let packet = ServerboundSignUpdate { pos, slot, lines };
                            bot.write_packet(packet);
                        });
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
                        let typing = typing_delay(&text_to_write);
                        // Line 1 is the typed value, lines 2-4 echo what Hypixel
                        // pre-filled, exactly what vanilla's SignEditScreen sends.
                        let lines = sign_text::update_lines(pos, slot, text_to_write);
                        // Typed, not pasted in the same frame. Spawned so packet
                        // handling is not held up; dropped if the listing ended.
                        let bot = bot.clone();
                        let state = state.clone();
                        let generation = state.command_generation.load(Ordering::SeqCst);
                        tokio::spawn(async move {
                            tokio::time::sleep(typing).await;
                            if *state.bot_state.read() != BotState::Selling
                                || state.command_generation.load(Ordering::SeqCst) != generation
                            {
                                debug!("[Auction] Sign abandoned: the listing ended meanwhile");
                                return;
                            }
                            info!("[Auction] Sign lines sent: {:?}", lines);
                            let packet = ServerboundSignUpdate { pos, slot, lines };
                            bot.write_packet(packet);
                        });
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
                    // Nor does an open window: its id means nothing on the next
                    // server, so no click or close may go out for it.
                    state.handlers.clear_window_tracking();
                    state.instant_buy.store(INSTANT_BUY_OFF, Ordering::Release);
                    state.bed_timing_active.store(false, Ordering::Relaxed);
                    state
                        .grace_period_spam_active
                        .store(false, Ordering::Relaxed);
                    LIMBO_LEFT.store(true, Ordering::SeqCst);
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
    // When commands panicked (`mono_ms`), within the last PANIC_WINDOW_MS.
    let mut panics: Vec<u64> = Vec::new();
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
                COMMAND_EXECUTING.store(true, Ordering::SeqCst);
                // A leftover-window close being written finishes first.
                // It takes well under 1 ms; still set after 200 ms, the closer
                // died in between, and waiting on would block every command.
                let wait_from = mono_ms();
                while LEFTOVER_CLOSE_IN_FLIGHT.load(Ordering::SeqCst) {
                    if mono_ms().saturating_sub(wait_from) >= 200 {
                        warn!("[GUI] Leftover-window closer is stuck — going on without it");
                        LEFTOVER_CLOSE_IN_FLIGHT.store(false, Ordering::SeqCst);
                        break;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(1)).await;
                }
                // A panic costs this one command, not every command after it.
                let run = std::panic::AssertUnwindSafe(execute_command(&bot, &cmd, &state));
                let outcome = futures::FutureExt::catch_unwind(run).await;
                if let Err(e) = outcome {
                    error!(
                        "[CommandProcessor] {:?} panicked, command dropped: {}",
                        cmd.command_type,
                        crate::utils::panic_text(&*e)
                    );
                    drop(e);
                    // As after a queue timeout: Idle, and no flow left half open
                    // (the next command closes any open window first) and no
                    // buy click still armed.
                    state.instant_buy.store(INSTANT_BUY_OFF, Ordering::Release);
                    state
                        .grace_period_spam_active
                        .store(false, Ordering::Relaxed);
                    state.bed_timing_active.store(false, Ordering::Relaxed);
                    order_click_done();
                    *state.manage_orders_deadline.write() = None;
                    *state.bot_state.write() = BotState::Idle;
                    let now = mono_ms();
                    panics.push(now);
                    if panics_need_restart(&mut panics, now) {
                        error!(
                            "[CommandProcessor] {} panics within 10 minutes — restarting",
                            panics.len()
                        );
                        crate::utils::exit_after_panic(std::time::Duration::from_millis(now)).await;
                    }
                }
                COMMAND_EXECUTING.store(false, Ordering::SeqCst);
                // Time first, so a reader that sees the count sees its time.
                LAST_EXECUTED_AT_MS.store(mono_ms(), Ordering::SeqCst);
                COMMANDS_EXECUTED.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

/// How far back command panics count.
const PANIC_WINDOW_MS: u64 = 10 * 60 * 1000;
/// This many command panics in that time mean the client itself is broken.
const PANICS_BEFORE_RESTART: usize = 3;

/// Whether the process should start over: too many recent panics, and up long
/// enough that the restart comes at once. Before that it keeps trying.
/// Forgets panics (`mono_ms` times) older than [`PANIC_WINDOW_MS`].
fn panics_need_restart(panics: &mut Vec<u64>, now_ms: u64) -> bool {
    panics.retain(|at| now_ms.saturating_sub(*at) < PANIC_WINDOW_MS);
    panics.len() >= PANICS_BEFORE_RESTART
        && now_ms >= crate::utils::PANIC_EXIT_MIN_UPTIME.as_millis() as u64
}

/// Commands handed to the bot task ([`BotClient::send_command`]) and how many
/// of them `execute_command` has finished, with when the last one finished
/// (`mono_ms`). The queue uses them to see that a command which never goes
/// busy (a chat line, a skipped order) is really done.
static COMMANDS_DISPATCHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static COMMANDS_EXECUTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_EXECUTED_AT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// When the last ContainerClose went out (`mono_ms`, 0 = never).
static LAST_CLOSE_SENT_AT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A command's first packet goes at least one server tick after our last
/// ContainerClose, as with SafeClose's own wait: the close and the command
/// then reach Hypixel in order and in different ticks. Matters when the
/// window was closed just before the command started (a lost buy closes its
/// view and goes Idle; the leftover-window closer).
const CLOSE_TO_COMMAND_GAP_MS: u64 = 50;

/// How long to hold a command's first packet after a close sent at
/// `closed_at` (`mono_ms`, 0 = never), at `now`.
fn close_gap_wait_ms(now: u64, closed_at: u64) -> u64 {
    if closed_at == 0 {
        return 0;
    }
    CLOSE_TO_COMMAND_GAP_MS.saturating_sub(now.saturating_sub(closed_at))
}

/// Windows the Event::Packet handler has seen open, ever. A claim whose count
/// did not move since its `/ah` got no window at all.
static WINDOWS_OPENED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// ── Manage Orders: never yield to a buy between a click and its reaction ────
//
// Every ManageOrders type (collect-only, the login cleanup's targeted cancels,
// cancel_open) gives way to an AH buy, but only at a settled point: not
// between a click (or the `/bz` that opens the menu) and the window reaction
// it asks for. A buy cut in there would SafeClose and `/viewauction` while
// Hypixel is still opening the order's next window: overlapping GUI traffic no
// vanilla player produces. The wait is bounded, so a
// click whose reaction never comes cannot hold a buy for more than
// [`ORDER_CLICK_SETTLE_MAX_MS`].

/// A Manage Orders click (or `/bz`) is waiting for its reaction.
static ORDER_CLICK_PENDING: AtomicBool = AtomicBool::new(false);
/// When that click went out (`mono_ms`).
static ORDER_CLICK_AT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// [`WINDOWS_OPENED`] when that click went out: a newer window is its reaction.
static ORDER_CLICK_WINDOWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Longest a buy waits for a Manage Orders click to settle: Hypixel answers a
/// menu click in ~50-110 ms (median), so this is several times that.
pub const ORDER_CLICK_SETTLE_MAX_MS: u64 = 500;

/// When Hypixel last confirmed a bazaar cancel in chat (`mono_ms`, 0 = never).
static ORDER_CANCELLED_AT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Orders the last read of the orders window could still have claimed after
/// the one it clicked (0 for a targeted run).
static ORDERS_LEFT_TO_CLAIM: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
/// Orders past their age limit the last window read showed, without the one
/// clicked then.
static ORDERS_LEFT_TO_CANCEL: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// How long a cancel click still has to wait at `now` after the cancel
/// confirmed at `cancelled_at` (`mono_ms`, 0 = never).
fn cancel_cooldown_left_ms(now: u64, cancelled_at: u64, cooldown: u64) -> u64 {
    if cancelled_at == 0 {
        return 0;
    }
    cooldown.saturating_sub(now.saturating_sub(cancelled_at))
}

/// Wait until Hypixel accepts another cancel. No click is pending meanwhile,
/// so a waiting AH buy takes over as at any settled point. False when this
/// flow no longer owns the bot: the caller must return without touching it.
/// True as well when the window is gone; the caller checks that itself.
async fn wait_cancel_cooldown(state: &BotClientState, window_id: u8, generation: u64) -> bool {
    let cooldown = ORDER_CANCEL_COOLDOWN_MS + human_timing::pause_ms(&mut rand::rng(), 300);
    loop {
        if !owns_manage_orders(state, generation) {
            return false;
        }
        if *state.last_window_id.read() != window_id {
            return true;
        }
        let left = cancel_cooldown_left_ms(
            mono_ms(),
            ORDER_CANCELLED_AT_MS.load(Ordering::SeqCst),
            cooldown,
        );
        if left == 0 {
            return true;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(left.min(100))).await;
    }
}

/// After a claim: queue another collect-only pass when the window showed more
/// orders to claim, instead of waiting for the next routine visit. Never
/// carries `cancel_open`: without a target that cancels whatever comes first.
/// The login cleanup and the pre-break
/// pass make their own visits.
fn requeue_claims(state: &BotClientState) {
    requeue_orders(state, ORDERS_LEFT_TO_CLAIM.load(Ordering::SeqCst), "claim");
}

/// The same after a *confirmed* cancel, for other orders past their age limit.
/// One cancel per 150 s visit left dead buy orders up far past their age limit.
/// Each pass counts anew and only a confirmed
/// cancel gets here, so it ends.
fn requeue_cancels(state: &BotClientState) {
    requeue_orders(
        state,
        ORDERS_LEFT_TO_CANCEL.load(Ordering::SeqCst),
        "cancel",
    );
}

fn requeue_orders(state: &BotClientState, left: usize, what: &str) {
    if left == 0 || crate::bazaar_cleanup::ignores_ah_window() {
        return;
    }
    let queue = state.command_queue.read().clone();
    let Some(queue) = queue else { return };
    // The running command is this one: only a queued one makes this needless.
    if queue.has_queued_manage_orders() {
        return;
    }
    info!(
        "[ManageOrders] {} more order(s) to {} — re-queuing ManageOrders",
        left, what
    );
    queue.enqueue(
        crate::types::CommandType::ManageOrders {
            cancel_open: false,
            target_item: None,
        },
        crate::types::CommandPriority::Normal,
        false,
    );
}

/// Whether a Manage Orders click has settled: none pending, a window opened
/// since it went out, or it is [`ORDER_CLICK_SETTLE_MAX_MS`] old.
pub fn order_click_settled(
    pending: bool,
    clicked_at_ms: u64,
    now_ms: u64,
    windows_at_click: u64,
    windows_now: u64,
) -> bool {
    !pending
        || windows_now != windows_at_click
        || now_ms.saturating_sub(clicked_at_ms) >= ORDER_CLICK_SETTLE_MAX_MS
}

/// Note a Manage Orders packet that waits for a reaction (no state check: the
/// command itself, before its `/bz`).
fn stamp_order_click() {
    ORDER_CLICK_WINDOWS.store(WINDOWS_OPENED.load(Ordering::SeqCst), Ordering::SeqCst);
    ORDER_CLICK_AT_MS.store(mono_ms(), Ordering::SeqCst);
    ORDER_CLICK_PENDING.store(true, Ordering::SeqCst);
}

/// Claim the right to click for a Manage Orders flow: true while the bot is
/// still in ManagingOrders, and the click is then marked pending under the
/// state lock, so [`BotClient::try_yield_manage_orders`] can never hand the
/// bot to a buy between this check and the click. False once a buy took
/// over: the flow must not click (or touch the state) any more.
fn begin_order_click(state: &BotClientState, generation: u64) -> bool {
    let current = state.bot_state.read();
    let now_generation = state.command_generation.load(Ordering::SeqCst);
    if !flow_owns_bot(
        *current,
        BotState::ManagingOrders,
        (now_generation, generation),
    ) {
        debug!("[ManageOrders] An AH buy took over — not clicking");
        return false;
    }
    stamp_order_click();
    true
}

/// The pending Manage Orders click got its reaction (the flow saw it).
fn order_click_done() {
    ORDER_CLICK_PENDING.store(false, Ordering::SeqCst);
}

/// End a Manage Orders flow: Idle, but only if it still owns the bot. A flow
/// a buy took over must not overwrite the buy's state.
fn end_manage_orders(state: &BotClientState, generation: u64) {
    if !owns_manage_orders(state, generation) {
        return;
    }
    // Before Idle: once that is set the next command may start.
    order_click_done();
    *state.manage_orders_deadline.write() = None;
    end_flow(state, BotState::ManagingOrders, generation);
}

/// Whether the Manage Orders run under command `generation` still owns the bot
/// (see [`flow_owns_bot`]): a later run has the same state.
fn owns_manage_orders(state: &BotClientState, generation: u64) -> bool {
    let now_state = *state.bot_state.read();
    let now_generation = state.command_generation.load(Ordering::SeqCst);
    flow_owns_bot(
        now_state,
        BotState::ManagingOrders,
        (now_generation, generation),
    )
}

/// Whether the flow that ran as `owner` under command `generation` still owns
/// the bot: same state, and no newer command started.
fn flow_owns_bot(now_state: BotState, owner: BotState, generation: (u64, u64)) -> bool {
    now_state == owner && generation.0 == generation.1
}

/// Hand the bot from a window flow to `next`, but only if that flow still owns
/// it. A flow keeps running for a moment after a buy or the queue timeout took
/// the bot away; a cut-off bazaar order would otherwise set Idle over the
/// listing that replaced it, and the listing would be dropped.
fn switch_flow(state: &BotClientState, owner: BotState, generation: u64, next: BotState) -> bool {
    let mut current = state.bot_state.write();
    let now_generation = state.command_generation.load(Ordering::SeqCst);
    if !flow_owns_bot(*current, owner, (now_generation, generation)) {
        debug!(
            "[Flow] {:?} ended after losing the bot (now {:?}), state left alone",
            owner, *current
        );
        return false;
    }
    *current = next;
    true
}

/// End a window flow: Idle, if it still owns the bot (see [`switch_flow`]).
fn end_flow(state: &BotClientState, owner: BotState, generation: u64) -> bool {
    switch_flow(state, owner, generation, BotState::Idle)
}

/// A claim that got no window this long after its `/ah` gives up, so a hung
/// claim (server restart, lag) no longer holds buys for the 60 s queue
/// timeout. The periodic claim sweep and the next purchase retry it.
const CLAIM_NO_WINDOW_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether a claim got no sign of life: still in its claim state, no newer
/// command started, and no window opened since its `/ah`.
fn claim_window_overdue(
    now_state: BotState,
    claim_state: BotState,
    generation: (u64, u64),
    windows_opened: (u64, u64),
) -> bool {
    now_state == claim_state && generation.0 == generation.1 && windows_opened.0 == windows_opened.1
}

/// Give up a claim whose `/ah` opened no window within
/// [`CLAIM_NO_WINDOW_GIVE_UP`]. Only for `/ah`: a late "Auction House" can
/// never be taken for a flip's auction view (the buy paths need "Auction
/// View" in the title, and nothing clicks it while Idle), so going Idle early
/// is safe. A late window is closed by the leftover-window closer, never
/// clicked. A claim by `/viewauction <uuid>` opens a BIN Auction View, which a
/// buy started meanwhile could take for its own, so it keeps the queue timeout.
///
/// `opened` is [`WINDOWS_OPENED`] read before the `/ah` was sent.
fn spawn_claim_window_guard(
    state: &BotClientState,
    claim_state: BotState,
    label: &'static str,
    opened: u64,
) {
    let generation = state.command_generation.load(Ordering::SeqCst);
    let bot_state = state.bot_state.clone();
    let command_generation = state.command_generation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(CLAIM_NO_WINDOW_GIVE_UP).await;
        let mut current = bot_state.write();
        if claim_window_overdue(
            *current,
            claim_state,
            (command_generation.load(Ordering::SeqCst), generation),
            (WINDOWS_OPENED.load(Ordering::SeqCst), opened),
        ) {
            *current = BotState::Idle;
            drop(current);
            warn!(
                "[{}] No window {} s after /ah — giving up so buys aren't held; the claim sweep retries it",
                label,
                CLAIM_NO_WINDOW_GIVE_UP.as_secs()
            );
        }
    });
}

/// How long a flow's window may stay open while the bot is Idle before it is
/// closed: about a player's reaction to a finished menu. Never under
/// [`LEFTOVER_WINDOW_MIN_MS`]: "Manage Auctions" is read for the web panel
/// 300 ms after it opens, and a close turns the menu back into the inventory.
const LEFTOVER_WINDOW_CLOSE_MEDIAN_MS: u64 = 500;
const LEFTOVER_WINDOW_MIN_MS: u64 = 450;
/// How often the leftover-window closer looks.
const LEFTOVER_WINDOW_POLL_MS: u64 = 50;

/// Set while `command_processor` runs a command. The leftover-window closer
/// only acts between commands: flows awaited inside `execute_command` (island
/// visit, profile swap, …) click their windows while Idle.
static COMMAND_EXECUTING: AtomicBool = AtomicBool::new(false);
/// Set while the leftover-window closer decides and writes a close. A command
/// does not start meanwhile, so its first packet never overtakes that close
/// (a close for an old window id after a new window opened is a packet no
/// client sends).
static LEFTOVER_CLOSE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// The window being watched by [`LeftoverWindows`].
#[derive(Debug, Clone, Copy)]
struct WatchedWindow {
    id: u8,
    generation: u64,
    /// Opened by (or used during) a bot flow, not asked for by hand.
    leftover: bool,
    /// `mono_ms` since which it has been open while Idle.
    idle_since: Option<u64>,
    wait_ms: u64,
}

/// Finds windows a flow left open when it went Idle: a listing's own "BIN
/// Auction View" that opened after the listing was done, the Bazaar Orders
/// window after Manage Orders, Manage Auctions after a claim, the auction view
/// Hypixel re-opens after a buy. The next command closed each of them in
/// SafeClose and waited 150 ms first; for a buy that was 150 ms later on the
/// auction. Closing them while Idle moves
/// that close off the buy path. Same packet (one ContainerClose for a window
/// that is open), no click.
///
/// A window counts as a leftover when it opened or was used while a flow ran
/// (any busy state), or opened while Idle before any newer command started
/// (the late reply to that flow). A window opened by a command that stays
/// Idle (a `/ah` typed in the panel, the island visit) is left alone.
#[derive(Debug, Default)]
struct LeftoverWindows {
    watched: Option<WatchedWindow>,
    /// Command generation last seen in a busy state.
    busy_generation: Option<u64>,
}

impl LeftoverWindows {
    /// One look. Returns the window to close now. `last_click_ms` is when the
    /// bot last clicked (`mono_ms`): a window clicked recently is in use.
    fn poll(
        &mut self,
        now_ms: u64,
        bot_state: BotState,
        window: Option<u8>,
        generation: u64,
        last_click_ms: u64,
        draw_wait_ms: impl FnOnce() -> u64,
    ) -> Option<u8> {
        let busy = !matches!(bot_state, BotState::Idle | BotState::GracePeriod);
        if busy {
            self.busy_generation = Some(generation);
        }
        let Some(id) = window else {
            self.watched = None;
            return None;
        };
        let fresh = self
            .watched
            .is_none_or(|w| w.id != id || w.generation != generation);
        if fresh {
            self.watched = Some(WatchedWindow {
                id,
                generation,
                leftover: busy || self.busy_generation == Some(generation),
                idle_since: None,
                wait_ms: 0,
            });
        }
        let watched = self.watched.as_mut()?;
        if busy {
            watched.leftover = true;
            watched.idle_since = None;
            return None;
        }
        if bot_state != BotState::Idle || !watched.leftover {
            watched.idle_since = None;
            return None;
        }
        let since = match watched.idle_since {
            Some(since) => since,
            None => {
                watched.wait_ms = draw_wait_ms();
                watched.idle_since = Some(now_ms);
                now_ms
            }
        };
        if now_ms.saturating_sub(since) < watched.wait_ms
            || now_ms.saturating_sub(last_click_ms) < watched.wait_ms
        {
            return None;
        }
        // Once: if the close does not take, the next command's SafeClose does.
        watched.leftover = false;
        Some(id)
    }
}

/// Close windows that flows left open, while the bot is Idle (see
/// [`LeftoverWindows`]). Runs for the life of the bot task.
async fn leftover_window_closer(bot: Client, state: BotClientState) {
    let mut windows = LeftoverWindows::default();
    loop {
        tokio::time::sleep(tokio::time::Duration::from_millis(LEFTOVER_WINDOW_POLL_MS)).await;
        if state.disconnect_requested.load(Ordering::Acquire) {
            return;
        }
        let bot_state = *state.bot_state.read();
        let window = state.handlers.current_window_id();
        let generation = state.command_generation.load(Ordering::SeqCst);
        let last_click = LAST_CLICK_AT_MS.load(Ordering::SeqCst);
        let Some(id) = windows.poll(mono_ms(), bot_state, window, generation, last_click, || {
            human_timing::pause_ms(&mut rand::rng(), LEFTOVER_WINDOW_CLOSE_MEDIAN_MS)
                .max(LEFTOVER_WINDOW_MIN_MS)
        }) else {
            continue;
        };
        // Announce the close, then re-check: a command starting now either
        // sees the flag and waits for the close, or is seen here and wins.
        LEFTOVER_CLOSE_IN_FLIGHT.store(true, Ordering::SeqCst);
        // azalea must hold the same container open: after a server switch
        // the tracked id can be stale, and a close for it is a packet no
        // client sends (left to SafeClose, as before).
        let still_ours = !COMMAND_EXECUTING.load(Ordering::SeqCst)
            && *state.bot_state.read() == BotState::Idle
            && state.command_generation.load(Ordering::SeqCst) == generation
            && state.handlers.current_window_id() == Some(id)
            && open_menu_id(&bot) == Some(i32::from(id));
        if still_ours {
            info!(
                "[GUI] Closing window {} ({}) left open by the last flow, so the next command doesn't have to",
                id,
                state.handlers.current_window_title().unwrap_or_default()
            );
            send_raw_close(&bot, id, &state.handlers);
        }
        LEFTOVER_CLOSE_IN_FLIGHT.store(false, Ordering::SeqCst);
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

    // A window closed just before this command (leftover-window closer, a lost
    // buy closing its view): keep one tick between that close and our first
    // packet, as SafeClose's own wait does.
    let gap = close_gap_wait_ms(mono_ms(), LAST_CLOSE_SENT_AT_MS.load(Ordering::SeqCst));
    if gap > 0 {
        debug!(
            "[SafeClose] Last close {} ms ago — waiting {} ms",
            CLOSE_TO_COMMAND_GAP_MS - gap,
            gap
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(gap)).await;
    }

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
            if human_timing::is_tip_command(message) && !tip_due() {
                info!("Skipping chat message {}: one /tip per 45-90 min", message);
                return;
            }
            info!("Sending chat message: {}", message);
            if message.starts_with('/') {
                if is_viewauction_command(message) {
                    // Arm the Idle auto-buy for the view this opens.
                    *state.manual_viewauction_at.write() = Some(std::time::Instant::now());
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
            // Coflnet challenge flip (overvalued on purpose, then corrected or
            // named in its dialog): never buy it. Normally the correction comes
            // 10 s after the flip, so this catches flips that waited in the queue.
            if let Some(flag) = crate::challenge::flag(
                Some(uuid),
                &flip.item_name,
                flip.received_at.unwrap_or_else(std::time::Instant::now),
            ) {
                warn!(
                    "[Challenge] Not buying '{}' ({}): {}",
                    flip.item_name,
                    uuid,
                    flag.describe()
                );
                return;
            }
            let chat_command = format!("/viewauction {}", uuid);

            // Bed flip (auction still in its grace period): the buy is timed to
            // the bed end, so first react like a player would. A non-bed flip
            // has its purchaseAt in the past and goes out at once.
            let purchase_at_in_ms = flip
                .purchase_at_ms
                .zip(unix_now_ms())
                .and_then(|(at, now)| at.checked_sub(now));
            let bed_delay = human_timing::bed_view_delay(&mut rand::rng(), purchase_at_in_ms);
            if let Some(delay) = bed_delay {
                // Busy but inert: no window flow runs in Claiming, so the queue
                // waits and nothing clicks a stray auction view meanwhile.
                *state.bot_state.write() = BotState::Claiming;
                info!(
                    "[AH] Bed flip: waiting {}ms before /viewauction (purchaseAt in {}ms)",
                    delay.as_millis(),
                    purchase_at_in_ms.unwrap_or_default()
                );
                tokio::time::sleep(delay).await;
                let now_state = *state.bot_state.read();
                if now_state != BotState::Claiming {
                    warn!(
                        "[AH] Bed flip '{}' dropped: state became {:?} during the wait",
                        flip.item_name, now_state
                    );
                    return;
                }
            }

            info!("Sending chat command: {}", chat_command);

            // Clear stale observer data from any previous window so the timing
            // comparison in the OpenScreen handler is accurate for THIS purchase.
            *state.window_open_info.write() = None;
            // Reset the bed/nugget classifier for THIS purchase.
            *state.last_buy_via_bed.write() = None;
            *state.last_buy_escrow_at_ms.write() = None;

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

            // The bot's own reaction time: flip arrived → /viewauction sent.
            // Everything after this is network + Hypixel, already covered by
            // the "/viewauction → …" timing lines.
            // The bed wait is deliberate, so it is left out of the panel figure.
            if let Some(received_at) = flip.received_at {
                let reaction = received_at.elapsed();
                crate::state::reaction_timing::record(
                    reaction.saturating_sub(bed_delay.unwrap_or_default()),
                );
                info!(
                    "[Timing] flip received → /viewauction sent: {:.2}ms",
                    reaction.as_secs_f64() * 1000.0
                );
            }

            // Store raw COFL purchaseAt timestamp.  It is only converted to a
            // local Instant later — and only when the auction turns out to be a
            // bed (grace-period) and bedtiming mode is enabled.
            *state.pending_purchase_at_ms.write() = flip.purchase_at_ms;
            STALE_CLOSE_WINDOW_ID.store(*state.last_window_id.read() as i32, Ordering::Relaxed);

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
            if is_duplicate_sell(item_name, *amount) {
                // Never goes busy, so the queue completes it after its 250 ms
                // idle check instead of the old ~5.5 s watchdog round trip.
                info!(
                    "[Bazaar] Skipping duplicate SELL {}x \"{}\" — the same offer was set up <{}s ago (items are in escrow)",
                    amount,
                    item_name,
                    DUPLICATE_SELL_WINDOW.as_secs()
                );
                return;
            }
            let inventory_names: Vec<String> = bot
                .menu()
                .map(|menu| {
                    let slots = menu.slots();
                    slots[menu.player_slots_range()]
                        .iter()
                        .filter_map(get_item_display_name_from_slot)
                        .collect()
                })
                .unwrap_or_default();
            if nothing_left_to_sell(item_name, &inventory_names) {
                info!(
                    "[Bazaar] Skipping SELL \"{}\" — already listed and none left in the inventory",
                    item_name
                );
                return;
            }
            if state.bazaar_at_limit.load(Ordering::Relaxed) {
                info!("[Bazaar] Attempting SELL order for \"{}\" despite at_limit flag (sell orders are critical)", item_name);
            }
            // Never above the best offer, never under the sell floor.
            let price_per_unit =
                sell_offer_price_for(item_name, item_tag.as_deref(), *price_per_unit);
            // Store order context so window/sign handlers can use it
            *state.bazaar_item_name.write() = item_name.clone();
            *state.bazaar_amount.write() = *amount;
            *state.bazaar_price_per_unit.write() = price_per_unit;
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
            crate::ah_claims::note_claim_started();
            *state.claiming_purchased.write() = false;
            // A sale stores its uuid in both the queue and the single slot; a
            // queued uuid also clears the slot copy, or the next claim reopens
            // an auction that was already collected ("This auction wasn't
            // found!"), a wasted GUI round trip.
            let popped = state.claim_sold_uuid_queue.write().pop_front();
            let uuid = {
                let mut last = state.claim_sold_uuid.write();
                match popped {
                    Some(u) => {
                        if last.as_deref() == Some(u.as_str()) {
                            *last = None;
                        }
                        Some(u)
                    }
                    None => last.take(),
                }
            };
            if let Some(uuid) = uuid {
                info!("Claiming sold item via direct /viewauction {}", uuid);
                send_chat_command(bot, &format!("/viewauction {}", uuid));
            } else {
                info!("Claiming sold items via /ah");
                let opened = WINDOWS_OPENED.load(Ordering::SeqCst);
                send_chat_command(bot, "/ah");
                *state.bot_state.write() = BotState::ClaimingSold;
                spawn_claim_window_guard(state, BotState::ClaimingSold, "ClaimSold", opened);
                return;
            }
            *state.bot_state.write() = BotState::ClaimingSold;
        }
        CommandType::ClaimPurchasedItem => {
            *state.claiming_purchased.write() = true;
            *state.claim_sold_uuid.write() = None;
            state.claim_sold_uuid_queue.write().clear();
            info!("Claiming purchased item via /ah");
            let opened = WINDOWS_OPENED.load(Ordering::SeqCst);
            send_chat_command(bot, "/ah");
            *state.bot_state.write() = BotState::ClaimingPurchased;
            spawn_claim_window_guard(state, BotState::ClaimingPurchased, "ClaimPurchased", opened);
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
            state.order_click_in_flight.store(false, Ordering::Release);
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
            order_click_done();
            // The /bz waits for its window like a click does: a buy does not
            // cut in before the Bazaar menu is up (see begin_order_click).
            stamp_order_click();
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
                let retry_gen = state.command_generation.clone();
                let retry_run = retry_gen.load(Ordering::SeqCst);
                let retry_wid = state.last_window_id.clone();
                let retry_bot = bot.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                    {
                        // Checked and stamped under the state lock: a buy that
                        // took over meanwhile gets no /bz behind its back.
                        // Nor does a later run, or it would send a second /bz right after its own.
                        let current = retry_state.read();
                        if *current != BotState::ManagingOrders
                            || retry_gen.load(Ordering::SeqCst) != retry_run
                        {
                            return;
                        }
                        if *retry_wid.read() > 0 {
                            return;
                        } // window open, handler working
                        stamp_order_click();
                    }
                    warn!("[ManageOrders] No window after 5 s — retrying /bz");
                    send_chat_command(&retry_bot, "/bz");

                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                    let mut current = retry_state.write();
                    if *current != BotState::ManagingOrders
                        || retry_gen.load(Ordering::SeqCst) != retry_run
                    {
                        return;
                    }
                    if *retry_wid.read() > 0 {
                        return;
                    }
                    warn!("[ManageOrders] Still no window after retry — forcing Idle");
                    *current = BotState::Idle;
                    drop(current);
                    order_click_done();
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
            // Return home — friend's island (/visit + slot 11) when visitfriend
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
    // Read after the state: a command bumps it before it sets its state.
    let generation = state.command_generation.load(Ordering::SeqCst);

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
                    let poll_deadline =
                        tokio::time::Instant::now() + tokio::time::Duration::from_millis(500);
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
                                    // Never sleep past the deadline: a whole 20 ms poll
                                    // made the first click 0-20 ms late.
                                    let left = wait_deadline
                                        .saturating_duration_since(tokio::time::Instant::now());
                                    tokio::time::sleep(
                                        left.min(tokio::time::Duration::from_millis(
                                            BED_WAIT_POLL_MS,
                                        )),
                                    )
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
                            end_flow(state, BotState::Purchasing, generation);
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
                                end_flow(state, BotState::Purchasing, generation);
                                return;
                            }
                            None => {}
                        }

                        if current_kind == "air" || current_kind.contains("air") {
                            info!("[AH] Bed timing: window closed");
                            state.bed_timing_active.store(false, Ordering::Relaxed);
                            send_raw_close(bot, window_id, &state.handlers);
                            end_flow(state, BotState::Purchasing, generation);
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
                            end_flow(state, BotState::Purchasing, generation);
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
                                end_flow(state, BotState::Purchasing, generation);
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
                    // Close BEFORE going Idle: the queue dispatches the next
                    // buy the moment it sees Idle, and a window still tracked
                    // open made that buy pay the 150 ms SafeClose wait.
                    // send_raw_close claims the window
                    // atomically, so the chat handler can't double-close it.
                    if *state.bot_state.read() == BotState::Purchasing {
                        send_raw_close(bot, window_id, &state.handlers);
                    }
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
                    }
                }
                // air = slot 31 never populated within the poll deadline.
                // The terminal-failure chat handler or 5s GUI watchdog will
                // clean up.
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
                end_flow(state, BotState::Purchasing, generation);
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
                    if !bazaar_pause(state, window_id, BAZAAR_CLICK_PAUSE_MS, false).await {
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
                    let f = find_bazaar_item_slot(&slots, &item_name);
                    if f.is_some() || tokio::time::Instant::now() >= poll_deadline {
                        break f;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
                };

                match found {
                    Some(i) => {
                        if !bazaar_pause(state, window_id, BAZAAR_CLICK_PAUSE_MS, true).await {
                            return;
                        }
                        info!("[Bazaar] Found item at slot {}", i);
                        click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;

                        // Hypixel ignores some of these clicks (timing identical to the
                        // ones that work) and the item page never
                        // opens, which used to cost the full 5 s GUI watchdog. Re-click
                        // once after 1 s, like a player would, if nothing has happened.
                        let retry_at = tokio::time::Instant::now()
                            + tokio::time::Duration::from_millis(BAZAAR_ITEM_RECLICK_MS);
                        while tokio::time::Instant::now() < retry_at {
                            if *state.last_window_id.read() != window_id {
                                return; // item page (or something else) opened
                            }
                            tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
                        }
                        if *state.last_window_id.read() == window_id
                            && *state.bazaar_step.read() == BazaarStep::SearchResults
                            && *state.bot_state.read() == BotState::Bazaar
                        {
                            warn!(
                                "[Bazaar] Item page did not open {}ms after clicking slot {} — clicking once more",
                                BAZAAR_ITEM_RECLICK_MS, i
                            );
                            click_window_slot(bot, &state.last_window_id, window_id, i as i16)
                                .await;
                        }
                    }
                    None => {
                        warn!(
                            "[Bazaar] Item \"{}\" not found in search results; going idle",
                            item_name
                        );
                        send_raw_close(bot, window_id, &state.handlers);
                        end_flow(state, BotState::Bazaar, generation);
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
                    end_flow(state, BotState::Bazaar, generation);
                    return;
                }

                if !bazaar_pause(state, window_id, BAZAAR_CONFIRM_PAUSE_MS, true).await {
                    return;
                }
                if !is_buy_order {
                    // Left over from an earlier refusal, it would make this
                    // offer look refused too; Hypixel says so again if it is.
                    state.bazaar_at_limit.store(false, Ordering::Relaxed);
                }
                info!("[Bazaar] Confirm screen: clicking slot {}", CONFIRM_SLOT);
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
                    if !is_buy_order {
                        let amount = *state.bazaar_amount.read();
                        let price_per_unit = *state.bazaar_price_per_unit.read();
                        crate::bazaar_sell_hold::hold_refused(&item_name, amount, price_per_unit);
                    }
                } else if state.bazaar_order_rejected.load(Ordering::Relaxed) {
                    warn!("[Bazaar] Order rejected (price not competitive) — not emitting BazaarOrderPlaced");
                } else {
                    let item = item_name.clone();
                    let amount = *state.bazaar_amount.read();
                    let price_per_unit = *state.bazaar_price_per_unit.read();
                    let total_value = amount as f64 * price_per_unit;
                    log_bazaar_order_placed(is_buy_order, &item, total_value);
                    if !is_buy_order {
                        note_sell_offer_placed(&item, amount, price_per_unit);
                    }
                    let _ = state.event_tx.send(BotEvent::BazaarOrderPlaced {
                        item_name: item,
                        amount,
                        price_per_unit,
                        is_buy_order,
                    });
                    info!("[Bazaar] ===== ORDER COMPLETE =====");
                }
                send_raw_close(bot, window_id, &state.handlers);
                end_flow(state, BotState::Bazaar, generation);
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
                if !bazaar_pause(state, window_id, BAZAAR_CLICK_PAUSE_MS, false).await {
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
                if !bazaar_pause(state, window_id, BAZAAR_CLICK_PAUSE_MS, false).await {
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
                    end_flow(state, BotState::InstaSelling, generation);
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

            human_wait(state, 300).await;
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
                    if let Some(i) = find_bazaar_item_slot(&slots, &item_name) {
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
                        end_flow(state, BotState::InstaSelling, generation);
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
                        end_flow(state, BotState::InstaSelling, generation);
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
                human_wait(state, 500).await;
                if !switch_flow(
                    state,
                    BotState::InstaSelling,
                    generation,
                    BotState::ManagingOrders,
                ) {
                    return;
                }
                // Reset and return to ManagingOrders so collect can retry
                info!("[InstaSell] Complete — returning to ManageOrders");
                *state.insta_sell_item.write() = None;
                *state.bazaar_step.write() = BazaarStep::Initial;
                state.inventory_full.store(false, Ordering::Relaxed);
                send_chat_command(bot, "/bz");
            }
        }
        BotState::ClaimingPurchased => {
            if window_title.contains("Auction House") {
                // Wait for ContainerSetContent to arrive and populate slots
                human_wait(state, 300).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                // Find the bids button by name like ClaimSold does for Manage
                // Auctions. The hardcoded slot 13 (from the TypeScript layout)
                // timed out on every claim in a "Co-op Auction House" there:
                // that layout does not put the button there.
                if let Some(i) = find_slot_by_name(&slots, "View Bids")
                    .or_else(|| find_slot_by_name(&slots, "Your Bids"))
                    .or_else(|| find_slot_by_name(&slots, "Bids"))
                {
                    info!("[ClaimPurchased] Clicking bids button at slot {}", i);
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                } else {
                    // Log what the window does hold, so the next log tells us the
                    // real button name instead of another silent timeout.
                    let names: Vec<String> = slots
                        .iter()
                        .take(36)
                        .enumerate()
                        .filter_map(|(i, s)| {
                            get_item_display_name_from_slot(s)
                                .map(|n| format!("{}={}", i, remove_mc_colors(&n)))
                        })
                        .collect();
                    warn!(
                        "[ClaimPurchased] No bids button found by name in \"{}\"; clicking slot 13. Slots: {}",
                        window_title,
                        names.join(", ")
                    );
                    click_window_slot(bot, &state.last_window_id, window_id, 13).await;
                }
            } else if window_title.contains("Bids") {
                info!("[ClaimPurchased] Your Bids opened - looking for Claim All or Sold item");
                // Wait for ContainerSetContent to arrive and populate slots
                human_wait(state, 300).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                let mut found = false;
                // First look for Claim All by name (most reliable, matches TypeScript pattern)
                if let Some(i) = find_slot_by_name(&slots, "Claim All") {
                    info!("[ClaimPurchased] Found Claim All at slot {}", i);
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                    send_raw_close(bot, window_id, &state.handlers);
                    end_flow(state, BotState::ClaimingPurchased, generation);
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
                        end_flow(state, BotState::ClaimingPurchased, generation);
                    }
                }
            } else if window_title.contains("BIN Auction View")
                || window_title.contains("Auction View")
            {
                info!("[ClaimPurchased] Auction View opened - clicking slot 31 to collect");
                human_wait(state, 200).await;
                click_window_slot(bot, &state.last_window_id, window_id, 31).await;
                send_raw_close(bot, window_id, &state.handlers);
                end_flow(state, BotState::ClaimingPurchased, generation);
            } else {
                // Unrecognized window while claiming purchased — close and go idle.
                warn!(
                    "[ClaimPurchased] Unexpected window '{}' — closing and going idle",
                    window_title
                );
                send_raw_close(bot, window_id, &state.handlers);
                end_flow(state, BotState::ClaimingPurchased, generation);
            }
        }
        BotState::ClaimingSold => {
            if window_title.contains("Auction House") {
                info!("[ClaimSold] Auction House opened - navigating to Manage Auctions (slot 15)");
                // Wait for ContainerSetContent to arrive and populate slots
                human_wait(state, 300).await;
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
                human_wait(state, 300).await;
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
                    end_flow(state, BotState::ClaimingSold, generation);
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
                        end_flow(state, BotState::ClaimingSold, generation);
                    }
                }
            } else if window_title.contains("BIN Auction View")
                || window_title.contains("Auction View")
            {
                info!("[ClaimSold] Auction detail opened - looking for Claim button");
                human_wait(state, 200).await;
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
                    end_flow(state, BotState::ClaimingSold, generation);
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
                let claim_state = state.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_millis(1500)).await;
                    if end_flow(&claim_state, BotState::ClaimingSold, generation) {
                        info!("[ClaimSold] No follow-up window after 1.5s, going idle");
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
                end_flow(state, BotState::ClaimingSold, generation);
            }
        }
        BotState::CancellingAuction => {
            // Cancel auction flow: /ah → Manage Auctions → find auction → Cancel Auction → Confirm
            if window_title.contains("Auction House") {
                info!("[CancelAuction] Auction House opened - navigating to Manage Auctions");
                human_wait(state, 300).await;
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
                human_wait(state, 300).await;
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
                    end_flow(state, BotState::CancellingAuction, generation);
                }
            } else if window_title.contains("BIN Auction View")
                || window_title.contains("Auction View")
            {
                info!("[CancelAuction] Auction detail opened - looking for Cancel Auction button");
                human_wait(state, 200).await;
                let menu = bot.menu().expect("client inventory unavailable");
                let slots = menu.slots();
                if let Some(i) = find_slot_by_name(&slots, "Cancel Auction") {
                    info!("[CancelAuction] Clicking Cancel Auction at slot {}", i);
                    click_window_slot(bot, &state.last_window_id, window_id, i as i16).await;
                } else {
                    info!("[CancelAuction] Cancel Auction button not found, closing window and going idle");
                    send_raw_close(bot, window_id, &state.handlers);
                    end_flow(state, BotState::CancellingAuction, generation);
                }
                // Watchdog: go idle if no follow-up window in 2s
                let cancel_state = state.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_millis(2000)).await;
                    if end_flow(&cancel_state, BotState::CancellingAuction, generation) {
                        info!("[CancelAuction] No follow-up window after 2s, going idle");
                    }
                });
            } else if window_title.contains("Confirm") {
                info!("[CancelAuction] Confirm window opened - confirming cancellation");
                human_wait(state, 200).await;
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
                    "confirm window",
                );
                end_flow(state, BotState::CancellingAuction, generation);
            }
        }
        BotState::Selling => {
            let sale = state.command_generation.load(Ordering::SeqCst);
            // Full auction creation flow matching TypeScript sellHandler.ts
            // Exact slot numbers from TypeScript: slot 15 (AH nav), slot 48 (BIN type),
            // slot 31 (price setter), slot 33 (duration), slot 29 (confirm), slot 11 (final confirm)

            // Wait for ContainerSetContent to populate slots
            tokio::time::sleep(human_pause(300)).await;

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
                        human_wait(state, 200).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 15).await;
                    }
                }
                AuctionStep::OpenManage => {
                    // "Manage Auctions" opened — find "Create Auction" button by name
                    if window_title.contains("Manage Auctions") {
                        if let Some(i) = find_slot_by_name(&slots, "Create Auction") {
                            // Check if auction limit reached (TypeScript: check lore for "maximum number")
                            let lore = get_item_lore_from_slot(&slots[i]);
                            let lore_text = lore.join(" ").to_lowercase();
                            if lore_text.contains("maximum") || lore_text.contains("limit") {
                                warn!("[Auction] Maximum auction count reached, going idle");
                                state.auction_at_limit.store(true, Ordering::Relaxed);
                                // The flip waits in the inventory: a slot swap
                                // may make room for it (ah_slot_swap).
                                if *state.auction_priced_count.read() <= 1 {
                                    crate::ah_slot_swap::note_waiting(
                                        &item_name,
                                        *state.auction_starting_bid.read(),
                                        *state.auction_duration_hours.read(),
                                        state.auction_item_id.read().clone(),
                                    );
                                }
                                send_raw_close(bot, window_id, &state.handlers);
                                end_flow(state, BotState::Selling, generation);
                                return;
                            }
                            info!("[Auction] Clicking Create Auction at slot {}", i);
                            *state.auction_step.write() = AuctionStep::ClickCreate;
                            human_wait(state, 200).await;
                            click_window_slot(bot, &state.last_window_id, window_id, i as i16)
                                .await;
                        } else {
                            warn!(
                                "[Auction] Create Auction not found in Manage Auctions, going idle"
                            );
                            send_raw_close(bot, window_id, &state.handlers);
                            end_flow(state, BotState::Selling, generation);
                        }
                    } else if window_title.contains("Create Auction")
                        && !window_title.contains("BIN")
                    {
                        // Co-op AH or similar: jumped directly to "Create Auction" — click slot 48 (BIN)
                        info!("[Auction] Skipped Manage Auctions, in Create Auction — clicking slot 48 (BIN)");
                        *state.auction_step.write() = AuctionStep::SelectBIN;
                        human_wait(state, 200).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 48).await;
                    } else if window_title.contains("Create BIN Auction") {
                        // Co-op AH opened "Create BIN Auction" directly (skipping Manage Auctions).
                        // Run the SelectBIN logic inline.
                        info!("[Auction] Co-op AH: jumped straight to Create BIN Auction, handling as SelectBIN");
                        clear_auction_preview_slot(bot, state, window_id, &slots).await;
                        if !place_listing_item(
                            bot,
                            state,
                            window_id,
                            generation,
                            &item_name,
                            item_slot_opt,
                        )
                        .await
                        {
                            return;
                        }
                        // Click slot 31 (price setter) — sign will open, handled in OpenSignEditor
                        tokio::time::sleep(human_pause(300)).await;
                        info!("[Auction] Co-op AH: clicking slot 31 (price setter)");
                        *state.auction_step.write() = AuctionStep::PriceSign;
                        click_window_slot(bot, &state.last_window_id, window_id, 31).await;
                    }
                }
                AuctionStep::ClickCreate => {
                    // "Create Auction" opened — click slot 48 (BIN auction type)
                    if window_title.contains("Create Auction") && !window_title.contains("BIN") {
                        info!("[Auction] Create Auction window opened, clicking slot 48 (BIN)");
                        *state.auction_step.write() = AuctionStep::SelectBIN;
                        human_wait(state, 200).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 48).await;
                    } else if window_title.contains("Create BIN Auction") {
                        // Hypixel sometimes opens "Create BIN Auction" directly after clicking
                        // "Create Auction" in Manage Auctions (skipping the type-select step).
                        // Run SelectBIN logic inline so the flow continues without getting stuck.
                        info!("[Auction] ClickCreate: jumped straight to Create BIN Auction, handling as SelectBIN");
                        // Clear a stuck item in the auction preview slot (same guard as SelectBIN).
                        clear_auction_preview_slot(bot, state, window_id, &slots).await;
                        if !place_listing_item(
                            bot,
                            state,
                            window_id,
                            generation,
                            &item_name,
                            item_slot_opt,
                        )
                        .await
                        {
                            return;
                        }
                        // Click slot 31 (price setter) — sign will open, handled in OpenSignEditor
                        tokio::time::sleep(human_pause(300)).await;
                        info!("[Auction] ClickCreate→SelectBIN: clicking slot 31 (price setter)");
                        *state.auction_step.write() = AuctionStep::PriceSign;
                        click_window_slot(bot, &state.last_window_id, window_id, 31).await;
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

                        if !place_listing_item(
                            bot,
                            state,
                            window_id,
                            generation,
                            &item_name,
                            item_slot_opt,
                        )
                        .await
                        {
                            return;
                        }
                        // Click slot 31 (price setter) — sign will open, handled in OpenSignEditor
                        tokio::time::sleep(human_pause(300)).await;
                        info!("[Auction] Clicking slot 31 (price setter)");
                        *state.auction_step.write() = AuctionStep::PriceSign;
                        click_window_slot(bot, &state.last_window_id, window_id, 31).await;
                    }
                }
                AuctionStep::SetDuration => {
                    // "Create BIN Auction" opened second time (setPrice=true, durationSet=false in TS)
                    // Click slot 33 to open "Auction Duration" window
                    if window_title.contains("Create BIN Auction") {
                        info!("[Auction] Price set, clicking slot 33 (duration)");
                        *state.auction_step.write() = AuctionStep::DurationSign;
                        human_wait(state, 200).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 33).await;
                    }
                }
                AuctionStep::DurationSign => {
                    // "Auction Duration" window opened — click slot 16 to open sign for duration
                    if window_title.contains("Auction Duration") {
                        info!("[Auction] Auction Duration window opened, clicking slot 16 (sign trigger)");
                        // Sign handler (OpenSignEditor) will fire and advance step to ConfirmSell
                        tokio::time::sleep(human_pause(200)).await;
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
                        // Another price than ours stops the listing. A price that can't
                        // be read does not.
                        let wanted = *state.auction_starting_bid.read();
                        match shown_listing_price(&slots) {
                            Some(shown) if shown == wanted => {
                                info!("[Auction] Price check: window shows {} coins, as wanted", shown)
                            }
                            Some(shown) => {
                                let id = state.auction_item_id.read().clone();
                                let skipped = id
                                    .as_deref()
                                    .filter(|id| crate::listing_guard::is_item_uuid(id))
                                    .is_some_and(note_wrong_price);
                                warn!(
                                    "[Auction] PRICE CHECK MISMATCH: \"{}\" shows {} coins, wanted {} — not listing it{}",
                                    item_name,
                                    shown,
                                    wanted,
                                    if skipped { ", skipping it until restart" } else { "" }
                                );
                                state.auction_sell_aborted.store(true, Ordering::Relaxed);
                                send_raw_close(bot, window_id, &state.handlers);
                                *state.bot_state.write() = BotState::Idle;
                                return;
                            }
                            None => info!(
                                "[Auction] Price check: no price found; slot 31 {:?} / slot 29 {:?}",
                                slots.get(31).map(|i| (get_item_display_name_from_slot(i), get_item_lore_from_slot(i))),
                                slots.get(29).map(|i| (get_item_display_name_from_slot(i), get_item_lore_from_slot(i)))
                            ),
                        }
                        info!("[Auction] Both price and duration set, clicking slot 29 (confirm item)");
                        *state.auction_step.write() = AuctionStep::FinalConfirm;
                        human_wait(state, 200).await;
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
                        tokio::time::sleep(human_pause(200)).await;
                        click_window_slot(bot, &state.last_window_id, window_id, 11).await;
                        tokio::time::sleep(human_pause(500)).await;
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
            if check_manage_orders_deadline(bot, state, window_id, generation) {
                return;
            }

            let cancel_open = state.manage_orders_cancel_open.load(Ordering::Relaxed);
            let target_item = state.manage_orders_target_item.read().clone();
            if window_title.contains("Bazaar") && !is_bazaar_orders_window_title(window_title) {
                // Bazaar page (main or category) — find "Manage Orders" button
                // dynamically.  Hypixel may rearrange slots across updates, so we
                // search by name instead of relying on a hardcoded slot index.
                human_wait(state, 300).await;
                if *state.last_window_id.read() != window_id
                    || !owns_manage_orders(state, generation)
                {
                    return;
                }
                let slots = bot.menu().expect("client inventory unavailable").slots();
                let manage_slot = find_slot_by_name(&slots, "Manage Orders")
                    .unwrap_or(MANAGE_ORDERS_FALLBACK_SLOT);
                info!(
                    "[ManageOrders] Bazaar window open, clicking Manage Orders (slot {})",
                    manage_slot
                );
                if !begin_order_click(state, generation) {
                    return;
                }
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
                tokio::time::sleep(human_pause(250)).await;
                if check_manage_orders_deadline(bot, state, window_id, generation) {
                    return;
                }
                // An AH buy may have taken over during the wait.
                if *state.last_window_id.read() != window_id
                    || !owns_manage_orders(state, generation)
                {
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
                let mut claimable_seen = 0usize;
                // Partly filled orders with something to claim, by slot.
                let mut part_sells: Vec<usize> = Vec::new();
                let mut part_buys: Vec<(usize, String)> = Vec::new();
                // Every sell offer the window shows (processed ones included),
                // as (item, unit price), and how many orders it showed at all.
                let mut live_sells: Vec<(String, f64)> = Vec::new();
                let mut orders_seen = 0usize;

                for (i, item) in slots.iter().enumerate() {
                    if let Some(name) = get_item_display_name_from_slot(item) {
                        let lore = get_item_lore_from_slot(item);
                        let name_key = normalize_bazaar_order_text(&name);
                        let identity = parse_bazaar_order_identity(&name, &lore);
                        if !should_treat_as_bazaar_order_slot(&name, identity.as_ref()) {
                            continue;
                        }
                        orders_seen += 1;
                        let shown_is_buy = identity
                            .as_ref()
                            .map(|(b, _)| *b)
                            .unwrap_or_else(|| is_buy_bazaar_order_name(&name));
                        // Counted before the processed filter: an order whose
                        // claim click did nothing is still waiting.
                        if is_order_claimable_from_lore(&lore) {
                            let partly = parse_filled_amount_from_lore(&lore)
                                .is_some_and(|(filled, total)| filled < total);
                            if !partly || crate::bazaar_cleanup::ignores_ah_window() {
                                claimable_seen += 1;
                            } else if shown_is_buy {
                                let price = parse_unit_price_from_lore(&lore).unwrap_or(0.0);
                                part_buys.push((i, partial_buy_key(&name, price)));
                            } else {
                                part_sells.push(i);
                            }
                        }
                        if !shown_is_buy {
                            let item_key = match &identity {
                                Some((_, item)) => item.clone(),
                                None => clean_order_item_name(&name, &identity),
                            };
                            live_sells
                                .push((item_key, parse_unit_price_from_lore(&lore).unwrap_or(0.0)));
                        }
                        if persistent_processed.read().contains(&name_key) {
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

                // Keep the persisted sell-offer records in line with the
                // window. An empty read (window not filled yet) proves nothing.
                if orders_seen > 0 {
                    sync_sell_offers_with_window(&live_sells);
                }

                let total_orders = sell_orders.len() + buy_orders.len();

                // Partly filled orders are no reason for a visit of their own:
                // the coins of a half-sold offer can wait, and a half-filled buy is better claimed
                // and listed once.
                let order_limit = crate::bazaar_tracker::BAZAAR_ORDER_LIMIT.load(Ordering::Relaxed);
                let held_buys = partial_buys_to_hold(
                    &part_buys,
                    &mut PARTIAL_BUYS.lock(),
                    orders_seen + PARTIAL_BUY_SCARCE_SLOTS > order_limit,
                    std::time::Instant::now(),
                );
                claimable_seen += part_buys.len() - held_buys.len();
                for order in sell_orders.iter_mut().chain(buy_orders.iter_mut()) {
                    if part_sells.contains(&order.0) || held_buys.contains(&order.0) {
                        order.4 = false;
                    }
                }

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
                    let _ = state.event_tx.send(BotEvent::BazaarOrdersSnapshot {
                        ingame_orders,
                        claimable: claimable_seen,
                        shown: orders_seen,
                    });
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
                // Full orders left for a follow-up pass once one is clicked now.
                // Partly filled ones don't count: two that keep filling would
                // re-queue each other without end.
                let is_part_buy = |slot: usize| part_buys.iter().any(|(s, _)| *s == slot);
                let to_claim = if target_item.is_some() {
                    0
                } else {
                    let buys = if inv_full {
                        0
                    } else {
                        buy_orders
                            .iter()
                            .filter(|o| o.4 && !is_part_buy(o.0))
                            .count()
                    };
                    sell_orders.iter().filter(|o| o.4).count() + buys
                };
                let to_cancel = if target_item.is_some() || cancel_open {
                    0
                } else {
                    sell_orders
                        .iter()
                        .chain(buy_orders.iter())
                        .filter(|o| {
                            !o.4 && should_cancel_open_order_due_to_age(o.2.clone(), cancel_mins)
                        })
                        .count()
                };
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
                                    .find(|o| o.4 && !is_part_buy(o.0))
                                    .or_else(|| buy_orders.iter().find(|o| o.4))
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
                        // Nothing else to do in this visit: take the coins of
                        // a partly sold offer while the window is open.
                        .or_else(|| {
                            sell_orders
                                .iter()
                                .find(|o| part_sells.contains(&o.0))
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
                        state.bazaar_at_limit.store(false, Ordering::Relaxed);
                        end_manage_orders(state, generation);
                    }
                    Some((
                        i,
                        order_name,
                        order_identity,
                        _processed_key,
                        claimable,
                        order_filled_amount,
                        order_amount,
                        order_unit_price,
                    )) => {
                        ORDERS_LEFT_TO_CANCEL.store(
                            to_cancel.saturating_sub(usize::from(!claimable)),
                            Ordering::SeqCst,
                        );
                        ORDERS_LEFT_TO_CLAIM.store(
                            to_claim - usize::from(claimable && to_claim > 0 && !is_part_buy(i)),
                            Ordering::SeqCst,
                        );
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
                                    end_manage_orders(state, generation);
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

                        // From here the AH countdown leaves the claim to finish,
                        // and a buy waits until the click got its reaction.
                        {
                            if !begin_order_click(state, generation) {
                                return;
                            }
                            state.order_click_in_flight.store(true, Ordering::Release);
                        }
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
                        let mut window_changed = false;
                        loop {
                            tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
                            // An AH buy took over once the click had settled: the
                            // window is the buy's now, so nothing here can tell
                            // whether the order was collected. The next visit sees it.
                            if !owns_manage_orders(state, generation) {
                                return;
                            }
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
                                window_changed = true;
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
                        order_click_done();

                        if !order_options_opened {
                            // No "Order options" window → order was collected by clicking.
                            // Emit the collected event.
                            info!(
                                "[ManageOrders] Order \"{}\" collected (no Order options opened)",
                                order_name
                            );
                            if order_is_buy {
                                // What fills from here on waits anew.
                                PARTIAL_BUYS
                                    .lock()
                                    .remove(&partial_buy_key(&order_name, order_unit_price));
                            }
                            let partly_filled =
                                order_filled_amount.is_some_and(|filled| filled < order_amount);
                            if !order_is_buy && !partly_filled {
                                // Fully filled and claimed: the next offer is a new lot.
                                match &order_identity {
                                    Some((_, item)) => forget_sell_offer(item),
                                    None => forget_sell_offer(&clean_order_item_name(
                                        &order_name,
                                        &order_identity,
                                    )),
                                }
                            }
                            let _ = state.event_tx.send(BotEvent::BazaarOrderCollected {
                                item_name: clean_order_item_name(&order_name, &order_identity),
                                is_buy_order: order_is_buy,
                                // Direct collection = fully filled. Use parsed filled
                                // amount from lore; falls back to tracker amount in handler.
                                claimed_amount: order_filled_amount,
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
                            end_manage_orders(state, generation);
                        }

                        // If there are more orders to claim, immediately
                        // re-queue ManageOrders so we don't wait for the
                        // next routine visit between each order. Not after a
                        // click without a reaction: the next pass would pick
                        // the same order again.
                        // Only re-queue when the order was collected directly
                        // (order_options_opened == false).  When Order options
                        // opened, the Order options handler takes over and will
                        // go Idle after it finishes — we must not re-queue here
                        // because that handler is still active.
                        if window_changed && !order_options_opened {
                            requeue_claims(state);
                        }
                    }
                }
            } else if window_title.to_lowercase().contains("order options") {
                // Hypixel opened "Order options" after clicking an order in the list.
                // This means the order is OPEN (not filled — filled orders collect on click).
                // After handling ONE order, close and go Idle (one order per cycle).

                // Read the options first, as a player does (the button poll below
                // answered in ~110 ms). An order click in flight cannot be
                // interrupted, so a waiting AH buy skips this.
                if !ah_buy_pending(state) {
                    tokio::time::sleep(human_pause(BAZAAR_CLICK_PAUSE_MS)).await;
                    if *state.last_window_id.read() != window_id
                        || !owns_manage_orders(state, generation)
                    {
                        return;
                    }
                }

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
                    end_manage_orders(state, generation);
                } else {
                    // Protect recently-placed orders (< 5 min) from cancellation,
                    // even in cancel_open (startup) mode.
                    // Not before a rest break: a buy must not stay open offline.
                    let too_young_to_cancel = is_order_below_min_cancel_age(&order_identity)
                        && !crate::bazaar_cleanup::PRE_BREAK.load(Ordering::Relaxed);
                    if too_young_to_cancel {
                        info!(
                        "[ManageOrders] Order \"{}\" is less than {} seconds old — too young to cancel",
                        order_name, MIN_ORDER_AGE_BEFORE_CANCEL_SECS
                    );
                    }

                    // Determine cancel_due_to_age BEFORE deciding whether to skip.
                    // This allows stale orders to be cancelled even in collect-only mode.
                    let age_cancel_reason = if cancel_open {
                        None
                    } else {
                        order_age_cancel_reason(
                            order_identity.clone(),
                            state.bazaar_order_cancel_minutes_per_million,
                        )
                    };
                    let cancel_due_to_age = age_cancel_reason.is_some();
                    // Name the cancelled sell offer's record by the same key
                    // the age decision used.
                    let sell_record_name = order_identity
                        .as_ref()
                        .map(|(_, item)| item.clone())
                        .unwrap_or_else(|| {
                            clean_order_item_name(&order_name, &order_identity_for_clean)
                        });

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
                        state.bazaar_at_limit.store(false, Ordering::Relaxed);
                        end_manage_orders(state, generation);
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

                        let mut partial_collected = false;
                        if let Some(cs) = collect_slot_probe {
                            // Partially filled order — collect before closing.
                            info!("[ManageOrders] Partially filled order \"{}\" — clicking Collect at slot {} (collect-only)", order_name, cs);
                            if *state.last_window_id.read() == window_id {
                                if !begin_order_click(state, generation) {
                                    return;
                                }
                                click_window_slot(bot, &state.last_window_id, window_id, cs as i16)
                                    .await;
                                if wait_for_collect_confirmation(
                                    bot,
                                    &state.last_window_id,
                                    &state.bot_state,
                                    window_id,
                                )
                                .await
                                {
                                    partial_collected = true;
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
                                            });
                                        // A partly filled BUY order keeps the rest open: it
                                        // is collected here and cancelled only once it is
                                        // `bazaar_buy_order_max_minutes` old (then the
                                        // cancel branch below collects and cancels).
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
                        end_manage_orders(state, generation);

                        // Re-queue so remaining claims are processed without
                        // waiting for the full periodic-check interval.
                        if partial_collected {
                            requeue_claims(state);
                        }
                    } else {
                        // cancel_open mode OR cancel_due_to_age: look for Cancel/Collect buttons.
                        info!(
                    "[ManageOrders] Order options window opened ({}) — looking for Cancel/Collect buttons",
                    if cancel_open { "startup cancel mode" } else { "cancel due to age" }
                );

                        let action_deadline =
                            tokio::time::Instant::now() + tokio::time::Duration::from_secs(3);
                        let cancelled_before = *state.manage_orders_cancelled.read();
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

                        if let (Some(reason), Some(_)) = (&age_cancel_reason, cancel_slot) {
                            info!(
                                "[ManageOrders] Open order \"{}\" will be cancelled (Order options): {}",
                                order_name, reason
                            );
                        }

                        if let Some(cs) = collect_slot {
                            if *state.last_window_id.read() == window_id {
                                info!(
                                    "[ManageOrders] Clicking Collect at slot {} in Order options",
                                    cs
                                );
                                if !begin_order_click(state, generation) {
                                    return;
                                }
                                click_window_slot(bot, &state.last_window_id, window_id, cs as i16)
                                    .await;
                                if wait_for_collect_confirmation(
                                    bot,
                                    &state.last_window_id,
                                    &state.bot_state,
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
                                        if !wait_cancel_cooldown(state, window_id, generation).await
                                        {
                                            return;
                                        }
                                        if *state.last_window_id.read() == window_id {
                                            info!("[ManageOrders] Clicking Cancel at slot {} after collecting in Order options", cancel_after);
                                            if !begin_order_click(state, generation) {
                                                return;
                                            }
                                            click_window_slot(
                                                bot,
                                                &state.last_window_id,
                                                window_id,
                                                cancel_after as i16,
                                            )
                                            .await;
                                            if wait_for_cancel_confirmation(
                                                &state.last_window_id,
                                                &state.bot_state,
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
                                                    if !*ctx_is_buy {
                                                        note_sell_offer_cancelled(
                                                            &sell_record_name,
                                                        );
                                                    }
                                                    let _ = state.event_tx.send(
                                                        BotEvent::BazaarOrderCancelled {
                                                            item_name: clean_order_item_name(
                                                                &order_name,
                                                                &order_identity_for_clean,
                                                            ),
                                                            is_buy_order: *ctx_is_buy,
                                                            already_collected: true,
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
                                if !wait_cancel_cooldown(state, window_id, generation).await {
                                    return;
                                }
                                if *state.last_window_id.read() == window_id {
                                    info!("[ManageOrders] Clicking Cancel at slot {} in Order options", cs);
                                    if !begin_order_click(state, generation) {
                                        return;
                                    }
                                    click_window_slot(
                                        bot,
                                        &state.last_window_id,
                                        window_id,
                                        cs as i16,
                                    )
                                    .await;
                                    if wait_for_cancel_confirmation(
                                        &state.last_window_id,
                                        &state.bot_state,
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
                                            if !*ctx_is_buy {
                                                note_sell_offer_cancelled(&sell_record_name);
                                            }
                                            let _ = state.event_tx.send(
                                                BotEvent::BazaarOrderCancelled {
                                                    item_name: clean_order_item_name(
                                                        &order_name,
                                                        &order_identity_for_clean,
                                                    ),
                                                    is_buy_order: *ctx_is_buy,
                                                    already_collected: false,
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
                        state.bazaar_at_limit.store(false, Ordering::Relaxed);
                        end_manage_orders(state, generation);

                        // Re-queue so remaining claims are processed promptly,
                        // and other orders past their age limit.
                        requeue_claims(state);
                        if *state.manage_orders_cancelled.read() > cancelled_before {
                            requeue_cancels(state);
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
                close_window_and_reopen_bz(bot, state, window_id, generation).await;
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
                human_wait(state, 300).await;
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
                // Confirmation page — "Selling whole inventory" (slot 11 in the
                // layout this was written for). Looked up by name like the other
                // steps; the slot names are logged for checking.
                human_wait(state, 300).await;
                if *state.last_window_id.read() != window_id {
                    return;
                }
                let slots = bot.menu().expect("client inventory unavailable").slots();
                let names: Vec<String> = slots
                    .iter()
                    .enumerate()
                    .take(27)
                    .filter_map(|(i, it)| {
                        get_item_display_name_from_slot(it).map(|n| format!("{}={}", i, n))
                    })
                    .collect();
                // After the confirm click Hypixel reopens the bazaar menu, which
                // lands here too (slot 11 is "Woods & Fishes" there): with no
                // "whole inventory" button and a bazaar title there is nothing to
                // confirm, so just close it.
                let confirm = match find_slot_by_name(&slots, "whole inventory") {
                    Some(s) => s,
                    None if window_title.contains("Bazaar") => {
                        debug!("[SellInventoryBz] Bazaar menu reopened after the sale — closing");
                        send_raw_close(bot, window_id, &state.handlers);
                        *state.bazaar_step.write() = BazaarStep::Initial;
                        end_flow(state, BotState::SellingInventoryBz, generation);
                        return;
                    }
                    None => 11,
                };
                info!(
                    "[SellInventoryBz] Confirmation window \"{}\" — clicking slot {} (slots: {})",
                    window_title,
                    confirm,
                    names.join(", ")
                );
                click_window_slot(bot, &state.last_window_id, window_id, confirm as i16).await;
                human_wait(state, 500).await;
                info!("[SellInventoryBz] Done — closing window and going idle");
                send_raw_close(bot, window_id, &state.handlers);
                *state.bazaar_step.write() = BazaarStep::Initial;
                end_flow(state, BotState::SellingInventoryBz, generation);
            }
        }
        BotState::CheckingCookie => {
            // Opened by /sbmenu — search every slot for a Booster Cookie buff indicator
            // (lore contains "Duration:"). Matches TypeScript cookieHandler.ts slot 51 check.
            info!("[Cookie] /sbmenu window opened — scanning for cookie buff...");
            human_wait(state, 500).await;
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
            human_wait(state, 300).await;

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
            human_wait(state, 500).await;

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
                human_wait(state, 500).await;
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
        // Last second of the grace period: Hypixel shows "Can buy in: Soon!"
        // with no number, which logged UNPARSABLE time.
        if tail.contains("soon") {
            return Some(1);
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
        // Older entries can still hold the gemstone icon glyph.
        if side == target_side && normalize_bazaar_order_text(item) == target_item {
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
    order_age_cancel_reason(order_identity, cancel_minutes_per_million).is_some()
}

/// Why an open order should be cancelled now (for the log), None to leave it.
///
/// - `bazaar_order_cancel_minutes_per_million = 0` still turns all age
///   cancels off; otherwise the value is no longer used here.
/// - Never during the login cleanup: it decides from API prices itself and
///   its collect passes must only collect.
/// - Buy orders: after `bazaar_buy_order_max_minutes` (default 30), not per
///   million and not for being outbid (they were cancelled at 5 min before,
///   while still the best bid).
/// - Sell offers: `bazaar_pricing::sell_relist` — only once
///   `bazaar_sell_relist_minutes` old and the market moved, never while
///   holding the best offer, never when the floor leaves no lower price.
fn order_age_cancel_reason(
    order_identity: Option<(bool, String)>,
    cancel_minutes_per_million: u64,
) -> Option<String> {
    if cancel_minutes_per_million == 0 || crate::bazaar_cleanup::is_active() {
        return None;
    }
    let (is_buy, item_name) = order_identity?;
    let now = unix_now();
    if is_buy {
        // No log entry: placed before tracking started, age unknown → leave it.
        let (placed, _) = last_logged_order_info(true, &item_name)?;
        let age = now.saturating_sub(placed.max(0) as u64);
        let max = crate::bazaar_pricing::buy_order_max_secs();
        return crate::bazaar_pricing::buy_order_cancel_due(age, max)
            .then(|| format!("buy order is {} min old (max {} min)", age / 60, max / 60));
    }
    let offer = sell_prices(&item_name);
    let placed = match offer {
        Some(o) => o.placed_unix,
        None => last_logged_order_info(false, &item_name)?.0.max(0) as u64,
    };
    let age = now.saturating_sub(placed);
    let Some(offer) = offer else {
        // No price on record (orders window lore unreadable): stale rule only.
        return (age >= crate::bazaar_pricing::SELL_STALE_SECS)
            .then(|| format!("sell offer is {} min old, price unknown", age / 60));
    };
    let quote = crate::bazaar_pricing::fresh_quote(&item_name, None);
    let input = crate::bazaar_pricing::SellRelistInput {
        age_secs: age,
        listed: offer.listed,
        relists: offer.relists,
        best_ask: quote.map(|q| q.best_ask).filter(|a| *a > 0.0),
        best_bid: quote.map(|q| q.best_bid),
        lowest_recommendation: offer.recommended,
        floor: crate::bazaar_pricing::sell_floor_now(&item_name),
        relist_after_secs: crate::bazaar_pricing::sell_relist_secs(),
    };
    let relist = crate::bazaar_pricing::sell_relist(&input)?;
    Some(format!(
        "sell offer @ {:.1} is {} min old (relists {}): {:?}{}",
        offer.listed,
        age / 60,
        offer.relists,
        relist.reason,
        relist
            .target
            .map_or(String::new(), |t| format!(", back at about {:.1}", t))
    ))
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
            Ok(()) => {
                sent.set(true);
                LAST_CLOSE_SENT_AT_MS.store(mono_ms(), Ordering::SeqCst);
            }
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

/// When the next `/tip` may run. Coflnet's autotip sends one every 180 s,
/// 15 an hour on the dot; a player tips now and then.
static NEXT_TIP_AT: parking_lot::Mutex<Option<std::time::Instant>> = parking_lot::Mutex::new(None);

/// Whether a `/tip` may run now; if so, the next one waits 45-90 min.
fn tip_due() -> bool {
    let now = std::time::Instant::now();
    let mut next = NEXT_TIP_AT.lock();
    if !human_timing::tip_allowed(*next, now) {
        return false;
    }
    *next = Some(now + human_timing::tip_gap(&mut rand::rng()));
    true
}

/// A fixed timer of `secs`, times a random 0.7-1.5 drawn on every call.
fn jittered_secs(secs: u64) -> std::time::Duration {
    human_timing::jitter_interval(&mut rand::rng(), std::time::Duration::from_secs(secs))
}

/// Wall-clock now in unix ms, as COFL's `purchaseAt` counts.
fn unix_now_ms() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

/// A pause around `median_ms` for the GUI steps a player paces by eye:
/// log-normal, never under 180 ms (see [`human_timing::pause_ms`]). The same
/// gap to the millisecond every time is a pattern no player produces.
fn human_pause(median_ms: u64) -> std::time::Duration {
    std::time::Duration::from_millis(human_timing::pause_ms(&mut rand::rng(), median_ms))
}

/// The command generation that last got a hesitation, so one command gets
/// at most one (listings and Manage Orders run against timeouts).
static LAST_HESITATION_GEN: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);

/// Whether an AH buy is running or waiting in the queue.
fn ah_buy_pending(state: &BotClientState) -> bool {
    *state.bot_state.read() == BotState::Purchasing
        || state
            .command_queue
            .read()
            .as_ref()
            .is_some_and(|queue| queue.critical_queued())
}

/// [`human_pause`], plus now and then a 0.8-2.5 s hesitation: at most one
/// per command, never while an AH buy is pending, and cut short the moment
/// one is queued. Not for steps that a sign or a tight deadline follows.
async fn human_wait(state: &BotClientState, median_ms: u64) {
    tokio::time::sleep(human_pause(median_ms)).await;
    let Some(extra_ms) = human_timing::hesitation_ms(&mut rand::rng()) else {
        return;
    };
    let generation = state.command_generation.load(Ordering::SeqCst);
    if ah_buy_pending(state) || LAST_HESITATION_GEN.swap(generation, Ordering::AcqRel) == generation
    {
        return;
    }
    let until = tokio::time::Instant::now() + tokio::time::Duration::from_millis(extra_ms);
    while tokio::time::Instant::now() < until {
        if ah_buy_pending(state) || state.command_generation.load(Ordering::SeqCst) != generation {
            return;
        }
        let left = until - tokio::time::Instant::now();
        tokio::time::sleep(left.min(tokio::time::Duration::from_millis(50))).await;
    }
}

/// Wait before acting on a bazaar window, as a player who has to find the
/// button does. `hesitate` allows [`human_wait`]'s hesitation; leave it off
/// when the click may open a sign. Returns false when the window was replaced
/// or another command (an AH buy) took over meanwhile; the caller must then
/// not click.
async fn bazaar_pause(
    state: &BotClientState,
    window_id: u8,
    median_ms: u64,
    hesitate: bool,
) -> bool {
    let generation = state.command_generation.load(Ordering::SeqCst);
    if hesitate {
        human_wait(state, median_ms).await;
    } else {
        tokio::time::sleep(human_pause(median_ms)).await;
    }
    *state.last_window_id.read() == window_id
        && *state.bot_state.read() == BotState::Bazaar
        && state.command_generation.load(Ordering::SeqCst) == generation
}

// Medians; the old `base + 0-60%` jitter had these as its median.
const BAZAAR_CLICK_PAUSE_MS: u64 = 325;
const BAZAAR_CONFIRM_PAUSE_MS: u64 = 455;

/// How long typing `text` into a sign takes.
fn typing_delay(text: &str) -> std::time::Duration {
    std::time::Duration::from_millis(human_timing::typing_ms(
        &mut rand::rng(),
        text.chars().count(),
    ))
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
    tokio::time::sleep(human_pause(390)).await;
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
        tokio::time::sleep(human_pause(390)).await;
    }
    if !predicted_cursor_empty(bot) {
        warn!("[UseItem] Cursor still holds a stack after the move; closing returns it");
    }
    write_container_close(bot, 0);
    tokio::time::sleep(human_pause(260)).await;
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
    tokio::time::sleep(human_pause(650)).await;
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
/// Hypixel said so in chat and the refreshed list is open (or another window
/// replaced this one), `false` on timeout (the click was likely ignored).
///
/// The click has its reaction once this returns. `false` too when an AH buy
/// took the bot over meanwhile: the window is the buy's then, so a changed
/// window proves nothing about the order. Hypixel's "[Bazaar] Cancelled!"
/// line proves the cancel in every case.
async fn wait_for_cancel_confirmation(
    last_window_id: &Arc<RwLock<u8>>,
    bot_state: &Arc<RwLock<BotState>>,
    window_id: u8,
) -> bool {
    let confirmed = wait_for_cancel_confirmation_inner(bot_state, last_window_id, window_id).await;
    order_click_done();
    confirmed
}

async fn wait_for_cancel_confirmation_inner(
    bot_state: &Arc<RwLock<BotState>>,
    last_window_id: &Arc<RwLock<u8>>,
    window_id: u8,
) -> bool {
    let deadline = tokio::time::Instant::now()
        + tokio::time::Duration::from_secs(ORDER_CANCEL_CONFIRMATION_TIMEOUT_SECS);
    let clicked_at = ORDER_CLICK_AT_MS.load(Ordering::SeqCst).max(1);
    let mut moved_at: Option<tokio::time::Instant> = None;
    loop {
        // Short, so this flow ends before the refreshed list's own handler
        // (180 ms after it opens at the earliest) picks another order.
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        let owned = *bot_state.read() == BotState::ManagingOrders;
        let open_now = *last_window_id.read();
        let moved = !owned || open_now != window_id;
        if ORDER_CANCELLED_AT_MS.load(Ordering::SeqCst) >= clicked_at {
            // The chat line comes about 90 ms before the refreshed list (1200
            // cancels). Ending here would close a window Hypixel is already
            // replacing and let a buy cut in before the list opens.
            if moved || mono_ms().saturating_sub(clicked_at) >= ORDER_CLICK_SETTLE_MAX_MS {
                return true;
            }
        } else if moved {
            // The line may still be on its way. A window that only went away
            // (server transfer, Limbo) is no cancel.
            let since = *moved_at.get_or_insert_with(tokio::time::Instant::now);
            if since.elapsed() >= tokio::time::Duration::from_millis(400) {
                return owned && open_now != 0;
            }
        } else if tokio::time::Instant::now() >= deadline {
            return false;
        }
    }
}

/// After clicking a Collect button in a bazaar order management window, wait for
/// confirmation that the server processed the collection.  Returns `true` when
/// the Collect button disappears from the window (or the window itself changes),
/// `false` on timeout (meaning the collect click was likely not processed).
///
/// The click has its reaction once this returns. `false` too when an AH buy
/// took the bot over meanwhile: the window is the buy's then, so a changed
/// window proves nothing about the order.
async fn wait_for_collect_confirmation(
    bot: &Client,
    last_window_id: &Arc<RwLock<u8>>,
    bot_state: &Arc<RwLock<BotState>>,
    window_id: u8,
) -> bool {
    let confirmed =
        wait_for_collect_confirmation_inner(bot, last_window_id, bot_state, window_id).await;
    order_click_done();
    confirmed
}

async fn wait_for_collect_confirmation_inner(
    bot: &Client,
    last_window_id: &Arc<RwLock<u8>>,
    bot_state: &Arc<RwLock<BotState>>,
    window_id: u8,
) -> bool {
    let deadline = tokio::time::Instant::now()
        + tokio::time::Duration::from_secs(ORDER_ACTION_CONFIRMATION_TIMEOUT_SECS);
    loop {
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        if *bot_state.read() != BotState::ManagingOrders {
            return false;
        }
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
fn check_manage_orders_deadline(
    bot: &Client,
    state: &BotClientState,
    window_id: u8,
    generation: u64,
) -> bool {
    if !owns_manage_orders(state, generation) {
        return true;
    }
    // Copied out first: a guard in the `if let` would still be held at the
    // write() below and freeze the bot (see refuse_claim).
    let deadline = *state.manage_orders_deadline.read();
    if let Some(deadline) = deadline {
        if tokio::time::Instant::now() >= deadline {
            warn!("[ManageOrders] Internal deadline exceeded — closing window and going Idle");
            send_raw_close(bot, window_id, &state.handlers);
            // Clear the order-limit flag so new flips aren't blocked after timeout.
            state.bazaar_at_limit.store(false, Ordering::Relaxed);
            end_manage_orders(state, generation);
            return true;
        }
    }
    // Also abort if AH flips are incoming — ManageOrders would block the
    // AH purchase flow.  The order will be re-queued after the AH pause.
    // Not during the login bazaar cleanup: it lets only huge AH flips through,
    // and those preempt it via the queue anyway.
    // The pre-break pass likewise: flip intake is off by then.
    if state.bazaar_flips_paused.load(Ordering::Relaxed)
        && !crate::bazaar_cleanup::ignores_ah_window()
    {
        info!("[ManageOrders] AH flips incoming — aborting ManageOrders to free queue");
        send_raw_close(bot, window_id, &state.handlers);
        state.bazaar_at_limit.store(false, Ordering::Relaxed);
        end_manage_orders(state, generation);
        return true;
    }
    false
}

/// Close the current window and re-navigate to /bz so the ManagingOrders flow
/// can continue from a clean state.  A delay between the close and the
/// chat command gives the server time to process the ContainerClose before the
/// new /bz command arrives, and avoids "Sending packets too fast!" kicks.
/// Raised from 500 → 800 ms to reduce kick frequency under heavy GUI cycling.
async fn close_window_and_reopen_bz(
    bot: &Client,
    state: &BotClientState,
    window_id: u8,
    generation: u64,
) {
    if *state.last_window_id.read() == window_id {
        send_raw_close(bot, window_id, &state.handlers);
        tokio::time::sleep(tokio::time::Duration::from_millis(800)).await;
        // A buy may have taken over during the wait: then no /bz.
        if !begin_order_click(state, generation) {
            return;
        }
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

/// Price for `slot_count` items when `starting_bid` was for `priced_count`
/// (per-item price times the stack). None when it would not fit or be zero.
fn scaled_stack_bid(starting_bid: u64, priced_count: u32, slot_count: u32) -> Option<u64> {
    let priced = priced_count.max(1) as u128;
    let v = (starting_bid as u128) * (slot_count.max(1) as u128) / priced;
    (v > 0 && v <= u64::MAX as u128).then_some(v as u64)
}

/// A stacked slot (e.g. 3x Sunny Side Goblin Omelette) whose price was set
/// for another count: list the whole stack at the per-item price times the
/// stack size instead of refusing it. Returns false if it can't be scaled.
fn rescale_stacked_listing(state: &BotClientState, item_name: &str, count: u32) -> bool {
    let bid = *state.auction_starting_bid.read();
    let priced = (*state.auction_priced_count.read()).max(1);
    let Some(new_bid) = scaled_stack_bid(bid, priced, count) else {
        return false;
    };
    info!(
        "[Auction] \"{}\": slot holds {}x, price was for {}x — listing the stack at {} ({} each)",
        item_name,
        count,
        priced,
        new_bid,
        new_bid / count.max(1) as u64
    );
    *state.auction_starting_bid.write() = new_bid;
    *state.auction_priced_count.write() = count.max(1);
    true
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

/// Click the item to list in a "Create BIN Auction" window, wherever it lies
/// in the inventory now (`listing_guard::resolve_listing`). Returns false when
/// nothing was clicked: the item isn't there for certain (window closed, bot
/// idle), its stack can't be priced, or another window has opened meanwhile.
async fn place_listing_item(
    bot: &Client,
    state: &BotClientState,
    window_id: u8,
    generation: u64,
    item_name: &str,
    item_slot: Option<u64>,
) -> bool {
    let item_id = state.auction_item_id.read().clone();
    tokio::time::sleep(human_pause(200)).await;
    // Read the slots now, not when the window opened: an item just returned
    // from the preview slot is only in the inventory now, sometimes a moment
    // later still.
    let mut found: Option<(usize, usize, i32)> = None;
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
        }
        let current_window = *state.last_window_id.read();
        if current_window != window_id {
            warn!(
                "[Auction] Window {} was replaced by {} before \"{}\" was placed — not clicking",
                window_id, current_window, item_name
            );
            return false;
        }
        let Ok(menu) = bot.menu() else {
            continue;
        };
        let player_start = *menu.player_slots_range().start();
        let held = held_items_in_window(&menu.slots(), player_start);
        found =
            crate::listing_guard::resolve_listing(&held, item_name, item_slot, item_id.as_deref())
                .map(|h| (h.slot, player_start + h.slot - 9, h.count as i32));
        if found.is_some() {
            break;
        }
    }
    let Some((held_slot, window_slot, count)) = found else {
        warn!(
            "[Auction] NOT LISTING \"{}\": it isn't in the inventory (id {:?}, expected slot {:?}) — nothing clicked, going idle",
            item_name, item_id, item_slot
        );
        send_raw_close(bot, window_id, &state.handlers);
        end_flow(state, BotState::Selling, generation);
        return false;
    };
    if item_slot.is_some_and(|s| s != held_slot as u64) {
        info!(
            "[Auction] \"{}\" moved from slot {:?} to {} — listing it from there",
            item_name, item_slot, held_slot
        );
    }
    let priced_count = *state.auction_priced_count.read();
    if stack_price_mismatch(count, priced_count)
        && !rescale_stacked_listing(state, item_name, count.max(0) as u32)
    {
        refuse_stacked_listing(bot, state, window_id, item_name, count.max(0) as u32);
        return false;
    }
    info!("[Auction] Clicking item at slot {}", window_slot);
    click_window_slot(bot, &state.last_window_id, window_id, window_slot as i16).await;
    true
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
        tokio::time::sleep(jittered_secs(1)).await;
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
    let cleanup = enable_bazaar_flips.load(Ordering::Relaxed)
        && crate::bazaar_cleanup::ENABLED.load(Ordering::Relaxed);
    let orders_cancelled = if cleanup {
        // The login bazaar cleanup (src/bazaar_cleanup.rs) runs right after
        // startup instead: it keeps orders that still hold the best price and
        // cancels only undercut/outbid ones, where this step cancelled all.
        info!("[Startup] Step 2/4: Deferred to the login bazaar cleanup (keeps top-priced orders)");
        0
    } else if enable_bazaar_flips.load(Ordering::Relaxed) {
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
    // Arm the cleanup before flips are let through, so no ordinary AH flip
    // slips in between; main.rs starts it on StartupComplete.
    if cleanup {
        crate::bazaar_cleanup::begin();
    }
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
                return false;
            }
        }
        *last = Some((key, std::time::Instant::now()));
    }
    crate::listing_guard::note_cancelled(&item_name);
    info!(
        "[CancelAuction] Auction cancelled ({}): '{}' @ {} coins",
        source, item_name, starting_bid
    );
    let _ = state.event_tx.send(BotEvent::AuctionCancelled {
        item_name,
        starting_bid,
    });
    true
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
mod unauctionable_tests {
    use super::{is_unauctionable, mark_unauctionable, refuses_listing};

    #[test]
    fn a_refused_price_stops_the_listing() {
        assert!(refuses_listing(
            "You may only auction common items at 5x their NPC sell price!"
        ));
        assert!(refuses_listing("You cannot auction this item!"));
        assert!(!refuses_listing("BIN Auction started for Farmer Orb!"));
        assert!(!refuses_listing(
            "You may only use this command after 4s on the server!"
        ));
    }

    #[test]
    fn a_second_wrong_price_skips_the_item() {
        let id = "test-wrong-price-5a6b7c8d";
        assert!(
            !super::note_wrong_price(id),
            "first time: may be tried again"
        );
        assert!(!is_unauctionable(id));
        assert!(super::note_wrong_price(id));
        assert!(is_unauctionable(id));
    }

    #[test]
    fn refused_item_ids_are_remembered_per_id() {
        let id = "test-unauctionable-0f1e2d3c";
        assert!(!is_unauctionable(id));
        assert!(mark_unauctionable(id), "first mark inserts");
        assert!(!mark_unauctionable(id), "second mark is a no-op");
        assert!(is_unauctionable(id));
        assert!(!is_unauctionable("test-some-other-item"));
    }
}

#[cfg(test)]
mod duplicate_sell_tests {
    use super::{
        forget_refunded_sell_offers, forget_sell_offer, is_duplicate_sell,
        note_sell_offer_cancelled, note_sell_offer_placed, note_sell_recommendation,
        parse_sell_undercut, refunded_sell_offer_key, sell_offer_key, sell_prices,
    };

    #[test]
    fn cofl_undercut_message_is_parsed() {
        let msg = "[§1C§6oflnet§f]§7: §7Your §asell§7-order for §b64x Enchanted Ink Sac§7 has been §cundercut§7 by an order of §b400x§7 at §a15,000.0§7 per unit (-1,899.9).";
        assert_eq!(
            parse_sell_undercut(msg),
            Some(("Enchanted Ink Sac".to_string(), 15_000.0))
        );
        let msg = "§7Your §asell§7-order for §b2x §5Recombobulator 3000§7 has been §cundercut§7 by an order of §b1x§7 at §a11,299,999.9§7 per unit (-0.1).";
        assert_eq!(
            parse_sell_undercut(msg),
            Some(("Recombobulator 3000".to_string(), 11_299_999.9))
        );
        assert_eq!(
            parse_sell_undercut("Recommending sell order: 2x Item at 30.1K per unit(1)"),
            None
        );
    }

    #[test]
    fn key_ignores_colours_icon_glyph_and_case() {
        assert_eq!(
            sell_offer_key("\u{e003} §aFine Sapphire Gemstone"),
            "fine sapphire gemstone"
        );
        assert_eq!(
            sell_offer_key("Enchanted Baked Potato"),
            "enchanted baked potato"
        );
    }

    #[test]
    fn sell_offer_records_track_price_recommendations_and_relists() {
        note_sell_offer_placed("Test Undercut Shard", 2, 50.0);
        note_sell_recommendation("§aTest Undercut Shard", 50.5);
        note_sell_recommendation("Test Undercut Shard", 49.9);
        note_sell_recommendation("Test Undercut Shard", 50.2);
        let rec = sell_prices("Test Undercut Shard").unwrap();
        assert_eq!(rec.listed, 50.0);
        assert_eq!(rec.recommended, Some(49.9));
        assert_eq!(rec.relists, 0);
        // A new offer with no cancel in between: a new lot, no recommendation.
        note_sell_offer_placed("Test Undercut Shard", 2, 49.9);
        let rec = sell_prices("Test Undercut Shard").unwrap();
        assert_eq!(rec.recommended, None);
        assert_eq!(rec.relists, 0);
        // Cancelled (refund chat) and put back: relist #1, then #2 via the
        // ManageOrders cancel.
        forget_refunded_sell_offers(
            "[Bazaar] Cancelled! Refunded 2x Test Undercut Shard from cancelling Sell Offer!",
        );
        assert_eq!(
            sell_prices("Test Undercut Shard"),
            None,
            "cancelled: not live"
        );
        note_sell_offer_placed("Test Undercut Shard", 2, 48.0);
        assert_eq!(sell_prices("Test Undercut Shard").unwrap().relists, 1);
        note_sell_offer_cancelled("test undercut shard");
        note_sell_offer_placed("Test Undercut Shard", 2, 47.0);
        assert_eq!(sell_prices("Test Undercut Shard").unwrap().relists, 2);
        // Claimed in full: gone, the next offer is a new lot.
        forget_sell_offer("Test Undercut Shard");
        assert_eq!(sell_prices("Test Undercut Shard"), None);
        // Recommendations for items we are not selling are ignored.
        note_sell_recommendation("Test Not Listed Shard", 1.0);
        assert_eq!(sell_prices("Test Not Listed Shard"), None);
    }

    #[test]
    fn refund_message_names_the_exact_item() {
        assert_eq!(
            refunded_sell_offer_key(
                "[Bazaar] Cancelled! Refunded 1,280x \u{e003} Fine Jasper Gemstone from cancelling Sell Offer!"
            ),
            Some("fine jasper gemstone".to_string())
        );
        assert_eq!(
            refunded_sell_offer_key(
                "[Bazaar] Cancelled! Refunded 1,234,567 coins from cancelling Buy Order!"
            ),
            None
        );
        // "Enchanted Diamond Block" must not cancel the "Enchanted Diamond" record.
        note_sell_offer_placed("Test Diamond", 1, 10.0);
        note_sell_offer_placed("Test Diamond Block", 1, 1000.0);
        forget_refunded_sell_offers(
            "[Bazaar] Cancelled! Refunded 1x Test Diamond Block from cancelling Sell Offer!",
        );
        assert!(sell_prices("Test Diamond").is_some());
        assert!(sell_prices("Test Diamond Block").is_none());
    }

    #[test]
    fn same_item_and_amount_right_after_setup_is_a_duplicate() {
        note_sell_offer_placed("\u{e003} Test Dup Gemstone", 28, 100.0);
        assert!(is_duplicate_sell("\u{e003} Test Dup Gemstone", 28));
        assert!(
            is_duplicate_sell("Test Dup Gemstone", 28),
            "glyph-free name matches"
        );
        assert!(
            !is_duplicate_sell("Test Dup Gemstone", 29),
            "different amount is a new sell"
        );
        assert!(!is_duplicate_sell("Test Other Gemstone", 28));
    }

    #[test]
    fn refund_or_claim_makes_the_item_sellable_again() {
        note_sell_offer_placed("Test Refund Fragment", 33, 100.0);
        forget_refunded_sell_offers("[Bazaar] Putting goods in escrow...");
        assert!(
            is_duplicate_sell("Test Refund Fragment", 33),
            "unrelated chat keeps it"
        );
        forget_refunded_sell_offers(
            "[Bazaar] Cancelled! Refunded 33x Test Refund Fragment from cancelling Sell Offer!",
        );
        assert!(!is_duplicate_sell("Test Refund Fragment", 33));

        // Nothing left to sell: only once listed, and only without stock.
        note_sell_offer_placed("\u{e003} Test Left Gemstone", 3, 100.0);
        assert!(super::nothing_left_to_sell("Test Left Gemstone", &[]));
        assert!(!super::nothing_left_to_sell(
            "Test Left Gemstone",
            &["⸕ Test Left Gemstone".to_string()]
        ));
        assert!(!super::nothing_left_to_sell("Test Unlisted Gemstone", &[]));
        forget_refunded_sell_offers(
            "[Bazaar] Cancelled! Refunded 3x Test Left Gemstone from cancelling Sell Offer!",
        );
        assert!(!super::nothing_left_to_sell("Test Left Gemstone", &[]));

        note_sell_offer_placed("Test Claim Book", 4, 100.0);
        forget_refunded_sell_offers(
            "[Bazaar] Claimed 4x Test Claim Book worth 1,000 coins bought for 250 each!",
        );
        assert!(!is_duplicate_sell("Test Claim Book", 4));
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn only_repeated_command_panics_restart_the_process() {
        use super::{panics_need_restart, PANIC_WINDOW_MS};
        let late = 60 * 60 * 1000;
        assert!(!panics_need_restart(&mut vec![late - 1, late], late));
        assert!(panics_need_restart(
            &mut vec![late - 2, late - 1, late],
            late
        ));
        // Old panics are forgotten.
        let mut old = vec![late - PANIC_WINDOW_MS, late - 1, late];
        assert!(!panics_need_restart(&mut old, late));
        assert_eq!(old.len(), 2);
        // Right after a start it keeps trying: no login loop.
        assert!(!panics_need_restart(&mut vec![1, 2, 3], 60_000));
    }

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
        assert_eq!(super::scaled_stack_bid(1_000_000, 1, 3), Some(3_000_000));
        assert_eq!(
            super::scaled_stack_bid(32_000_000, 32, 20),
            Some(20_000_000)
        );
        assert_eq!(super::scaled_stack_bid(0, 1, 3), None);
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
    fn listing_price_line_is_read_exactly() {
        use super::parse_listing_price as p;
        assert_eq!(p("§fItem price: §64,860,000 coins"), Some(4_860_000));
        assert_eq!(p("Item price: 1,440 coins"), Some(1_440));
        assert_eq!(p("Item price: 4.8M coins"), None);
        assert_eq!(p("Item price: 48k"), None);
        assert_eq!(p("Item price:"), None);
        assert_eq!(p("Price per unit: 12 coins"), None);
        assert_eq!(p("Creation fee: 1,200 coins"), None);
    }

    #[test]
    fn bazaar_search_takes_only_the_wanted_item() {
        for (display, wanted) in [
            ("§9Protection VI", "Protection VI"),
            ("§d§lUltimate Wise V", "Wise V"),
            ("\u{e008} Fine Amethyst Gemstone", "Fine Amethyst Gemstone"),
            ("Fine Amethyst Gemstone", "\u{e008} Fine Amethyst Gemstone"),
            ("Turbo-Mushrooms I", "Turbo Mushrooms I"),
        ] {
            assert!(is_bazaar_item(display, wanted), "{display} is {wanted}");
        }
        for (display, wanted) in [
            ("§9Blast Protection VI", "Protection VI"),
            ("§9Fire Protection VI", "Protection VI"),
            ("Protection VII", "Protection VI"),
            ("Enchanted Diamond Block", "Enchanted Diamond"),
            ("Enchanted Diamond", "Diamond"),
            ("Anything", ""),
        ] {
            assert!(
                !is_bazaar_item(display, wanted),
                "{display} is not {wanted}"
            );
        }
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
        // Final second: no number, just "Soon!".
        assert_eq!(
            extract_grace_seconds_from_lore(&live_grace_lore("Can buy in: Soon!")),
            Some(1)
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
    fn test_parse_order_amount_from_lore_sell_offer() {
        let sell = vec![
            "Sell Offer".to_string(),
            "Offer amount: 25x".to_string(),
            "Price per unit: 67,516.1 coins".to_string(),
        ];
        assert_eq!(parse_order_amount_from_lore(&sell), Some(25));
        let buy = vec!["Order amount: 2,560x".to_string()];
        assert_eq!(parse_order_amount_from_lore(&buy), Some(2560));
        assert_eq!(
            parse_order_amount_from_lore(&["Filled: 3/64".to_string()]),
            Some(64)
        );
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
    fn test_gemstone_icon_order_matches_plain_log_entry() {
        let item = format!(
            "fine unit test gemstone {}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        // The buy command has no icon; the orders window shows one.
        log_bazaar_order_placed(true, &item, 5_000_000.0);
        assert!(last_logged_order_timestamp(true, &format!("\u{E003} {}", item)).is_some());
        // A sell entry written with the icon by an older build still matches.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(bazaar_order_log_path())
                .unwrap();
            writeln!(
                f,
                "{}|sell|\u{E003} {}|1000000",
                chrono::Utc::now().timestamp(),
                item
            )
            .unwrap();
        }
        assert!(last_logged_order_timestamp(false, &item).is_some());
    }

    #[test]
    fn cancels_are_spaced_by_the_cooldown() {
        use super::cancel_cooldown_left_ms;
        assert_eq!(
            cancel_cooldown_left_ms(10_000, 0, 3_500),
            0,
            "no cancel yet"
        );
        assert_eq!(cancel_cooldown_left_ms(10_000, 8_000, 3_500), 1_500);
        assert_eq!(cancel_cooldown_left_ms(11_500, 8_000, 3_500), 0);
        assert_eq!(cancel_cooldown_left_ms(60_000, 8_000, 3_500), 0);
    }

    #[test]
    fn partly_filled_buys_wait_only_while_slots_are_scarce() {
        use super::{partial_buys_to_hold, PARTIAL_BUY_HOLD};
        let t0 = std::time::Instant::now();
        let mut waiting = std::collections::HashMap::new();
        let seen = vec![(12usize, "buy divan fragment@1.0".to_string())];
        assert_eq!(
            partial_buys_to_hold(&seen, &mut waiting, true, t0),
            vec![12]
        );
        // Enough free slots: claimed at once.
        assert!(partial_buys_to_hold(&seen, &mut waiting, false, t0).is_empty());
        // Waited long enough, counted from the first sight.
        assert!(partial_buys_to_hold(&seen, &mut waiting, true, t0 + PARTIAL_BUY_HOLD).is_empty());
        // Gone from the window: forgotten, a later fill starts anew.
        assert!(partial_buys_to_hold(&[], &mut waiting, true, t0).is_empty());
        assert!(waiting.is_empty());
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
        // The sidebar: SkyBlock's board, not a lobby's.
        let island = vec![
            "§712/21/26 §8m96AJ".to_string(),
            " \u{e067} §aYour Island".to_string(),
            "Purse: §6384,774,127".to_string(),
        ];
        assert!(sidebar_shows_skyblock(&island));
        assert!(sidebar_shows_skyblock(&["Piggy: §61,234".to_string()]));
        assert!(sidebar_shows_skyblock(&[
            " ⏣ §bVillage".to_string(),
            "§fPurse: §61".to_string()
        ]));
        let lobby = vec![
            "§fRank: §bMVP§c++".to_string(),
            "§fAchievements: §e1,234".to_string(),
            "§fLobby: §a#3".to_string(),
            "www.hypixel.net".to_string(),
        ];
        assert!(!sidebar_shows_skyblock(&lobby));
        assert!(!sidebar_shows_skyblock(&[]));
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
    fn a_flows_leftover_window_is_closed_once_idle_for_the_drawn_wait() {
        use super::{BotState, LeftoverWindows};
        let mut w = LeftoverWindows::default();
        // ManageOrders (generation 7) runs with window 40 open, then goes Idle.
        assert_eq!(
            w.poll(1_000, BotState::ManagingOrders, Some(40), 7, 0, || 0),
            None
        );
        assert_eq!(w.poll(1_050, BotState::Idle, Some(40), 7, 0, || 500), None);
        assert_eq!(
            w.poll(1_500, BotState::Idle, Some(40), 7, 0, || unreachable!()),
            None
        );
        assert_eq!(
            w.poll(1_550, BotState::Idle, Some(40), 7, 0, || unreachable!()),
            Some(40)
        );
        // Only once.
        assert_eq!(w.poll(1_600, BotState::Idle, Some(40), 7, 0, || 0), None);
    }

    #[test]
    fn a_late_window_of_the_last_flow_is_a_leftover_but_a_new_commands_is_not() {
        use super::{BotState, LeftoverWindows};
        let mut w = LeftoverWindows::default();
        // A listing (generation 3) ends; its own BIN Auction View opens 2.6 s
        // later while Idle, before any other command: closed.
        assert_eq!(w.poll(0, BotState::Selling, None, 3, 0, || 0), None);
        assert_eq!(w.poll(100, BotState::Idle, None, 3, 0, || 0), None);
        assert_eq!(w.poll(2_700, BotState::Idle, Some(12), 3, 0, || 450), None);
        assert_eq!(
            w.poll(3_150, BotState::Idle, Some(12), 3, 0, || 0),
            Some(12)
        );
        // A /ah sent from the panel (generation 4, stays Idle): left alone.
        assert_eq!(w.poll(5_000, BotState::Idle, Some(13), 4, 0, || 450), None);
        assert_eq!(w.poll(9_000, BotState::Idle, Some(13), 4, 0, || 450), None);
        // A manual /viewauction promoted to a buy: closed after the buy ends.
        assert_eq!(
            w.poll(9_050, BotState::Purchasing, Some(14), 5, 0, || 0),
            None
        );
        assert_eq!(w.poll(9_500, BotState::Idle, Some(14), 5, 0, || 450), None);
        assert_eq!(
            w.poll(9_950, BotState::Idle, Some(14), 5, 0, || 0),
            Some(14)
        );
    }

    #[test]
    fn a_window_is_not_closed_in_grace_period_or_right_after_a_click() {
        use super::{BotState, LeftoverWindows};
        let mut w = LeftoverWindows::default();
        assert_eq!(
            w.poll(0, BotState::ClaimingSold, Some(20), 9, 0, || 0),
            None
        );
        assert_eq!(
            w.poll(100, BotState::GracePeriod, Some(20), 9, 0, || 450),
            None
        );
        assert_eq!(
            w.poll(5_000, BotState::GracePeriod, Some(20), 9, 0, || 450),
            None
        );
        // Idle from 5 050; a click at 5 300 holds it until 5 750.
        assert_eq!(
            w.poll(5_050, BotState::Idle, Some(20), 9, 5_300, || 450),
            None
        );
        assert_eq!(
            w.poll(5_600, BotState::Idle, Some(20), 9, 5_300, || 0),
            None
        );
        assert_eq!(
            w.poll(5_750, BotState::Idle, Some(20), 9, 5_300, || 0),
            Some(20)
        );
        // Busy again (new flow) before the wait ran out: nothing.
        let mut w = LeftoverWindows::default();
        assert_eq!(w.poll(0, BotState::Bazaar, Some(21), 10, 0, || 0), None);
        assert_eq!(w.poll(50, BotState::Idle, Some(21), 10, 0, || 450), None);
        assert_eq!(
            w.poll(100, BotState::Purchasing, Some(21), 11, 0, || 0),
            None
        );
        assert_eq!(
            w.poll(2_000, BotState::Purchasing, Some(21), 11, 0, || 0),
            None
        );
    }

    #[test]
    fn a_command_waits_one_tick_after_a_close() {
        use super::close_gap_wait_ms;
        assert_eq!(close_gap_wait_ms(10_000, 0), 0);
        assert_eq!(close_gap_wait_ms(10_000, 9_997), 47);
        assert_eq!(close_gap_wait_ms(10_000, 9_950), 0);
        assert_eq!(close_gap_wait_ms(10_000, 5_000), 0);
    }

    #[test]
    fn a_claim_gives_up_only_when_no_window_opened_and_nothing_newer_ran() {
        use super::{claim_window_overdue, BotState};
        let s = BotState::ClaimingPurchased;
        assert!(claim_window_overdue(s, s, (5, 5), (40, 40)));
        // A window opened (the claim is moving, or a late one is coming in).
        assert!(!claim_window_overdue(s, s, (5, 5), (41, 40)));
        // The claim finished, or something else runs now.
        assert!(!claim_window_overdue(BotState::Idle, s, (5, 5), (40, 40)));
        assert!(!claim_window_overdue(
            BotState::Purchasing,
            s,
            (6, 5),
            (40, 40)
        ));
        assert!(!claim_window_overdue(s, s, (6, 5), (40, 40)));
    }

    #[test]
    fn an_order_click_settles_on_its_window_or_after_the_bound() {
        use super::{order_click_settled, ORDER_CLICK_SETTLE_MAX_MS};
        // Nothing pending: settled.
        assert!(order_click_settled(false, 1_000, 1_001, 7, 7));
        // Pending, fresh, no window yet: a buy must wait.
        assert!(!order_click_settled(true, 1_000, 1_100, 7, 7));
        assert!(!order_click_settled(
            true,
            1_000,
            1_000 + ORDER_CLICK_SETTLE_MAX_MS - 1,
            7,
            7
        ));
        // The reaction (a newer window) arrived.
        assert!(order_click_settled(true, 1_000, 1_050, 7, 8));
        // No reaction, but the wait is bounded.
        assert!(order_click_settled(
            true,
            1_000,
            1_000 + ORDER_CLICK_SETTLE_MAX_MS,
            7,
            7
        ));
    }

    #[test]
    fn manage_orders_yields_to_a_buy_only_at_a_settled_point_and_then_stops_clicking() {
        use super::{
            begin_order_click, end_manage_orders, stamp_order_click, BotClient, BotClientState,
            BotState, WINDOWS_OPENED,
        };
        use std::sync::atomic::Ordering;
        let bot = BotClient::new();
        // Not running ManageOrders: nothing to yield.
        bot.set_state(BotState::Idle);
        assert!(!bot.try_yield_manage_orders());

        // A click (or /bz) just went out and its window is not there yet.
        bot.set_state(BotState::ManagingOrders);
        stamp_order_click();
        assert!(!bot.try_yield_manage_orders());
        assert_eq!(bot.state(), BotState::ManagingOrders);
        // The reaction arrives: the buy may take over now.
        WINDOWS_OPENED.fetch_add(1, Ordering::SeqCst);
        assert!(bot.try_yield_manage_orders());
        assert_eq!(bot.state(), BotState::Idle);

        // The flow, still running, may not click once the buy took over, and
        // its end does not overwrite the buy's state.
        let flow = BotClientState::default();
        *flow.bot_state.write() = BotState::ManagingOrders;
        assert!(begin_order_click(&flow, 0));
        *flow.bot_state.write() = BotState::Purchasing;
        assert!(!begin_order_click(&flow, 0));
        end_manage_orders(&flow, 0);
        assert_eq!(*flow.bot_state.read(), BotState::Purchasing);
        *flow.bot_state.write() = BotState::ManagingOrders;
        end_manage_orders(&flow, 0);
        assert_eq!(*flow.bot_state.read(), BotState::Idle);
    }

    #[test]
    fn a_flow_that_lost_the_bot_leaves_the_state_alone() {
        use super::{end_flow, switch_flow, BotClientState, BotState};
        use std::sync::atomic::Ordering;
        let state = BotClientState::default();
        let generation = state.command_generation.load(Ordering::SeqCst);

        // A listing took over from the bazaar order.
        *state.bot_state.write() = BotState::Selling;
        assert!(!end_flow(&state, BotState::Bazaar, generation));
        assert_eq!(*state.bot_state.read(), BotState::Selling);

        // The next bazaar order runs: same state, newer command.
        *state.bot_state.write() = BotState::Bazaar;
        state.command_generation.fetch_add(1, Ordering::SeqCst);
        assert!(!end_flow(&state, BotState::Bazaar, generation));
        assert_eq!(*state.bot_state.read(), BotState::Bazaar);

        // Still its own: done.
        assert!(end_flow(&state, BotState::Bazaar, generation + 1));
        assert_eq!(*state.bot_state.read(), BotState::Idle);
        assert!(!switch_flow(
            &state,
            BotState::InstaSelling,
            generation + 1,
            BotState::ManagingOrders
        ));
        assert_eq!(*state.bot_state.read(), BotState::Idle);
    }

    #[test]
    fn limbo_ends_on_skyblock_or_after_the_bound() {
        use super::{is_limbo_message, limbo_over, LIMBO_HOLD_MAX_MS};
        assert!(is_limbo_message("You were spawned in Limbo."));
        assert!(!is_limbo_message(
            "[MVP+] Someone: You were spawned in Limbo."
        ));
        assert!(!limbo_over(60_000, 1_000, false));
        assert!(limbo_over(60_000, 1_000, true));
        assert!(limbo_over(1_000 + LIMBO_HOLD_MAX_MS, 1_000, false));
    }

    #[test]
    fn refused_claim_goes_idle_without_holding_the_state_lock() {
        let state = RwLock::new(BotState::ClaimingSold);
        if let Some(reason) = refuse_claim(&state, "This auction wasn't found!") {
            assert_eq!(reason, "auction not found, already claimed");
            // The caller's body may lock the state: no guard outlives the call.
            assert!(state.try_write().is_some());
        } else {
            panic!("refusal not recognised");
        }
        assert_eq!(*state.read(), BotState::Idle);

        // Not claiming, or not a refusal: untouched.
        *state.write() = BotState::Purchasing;
        assert!(refuse_claim(&state, "This auction wasn't found!").is_none());
        assert_eq!(*state.read(), BotState::Purchasing);
        *state.write() = BotState::ClaimingSold;
        assert!(refuse_claim(&state, "You collected 5 coins").is_none());
        assert_eq!(*state.read(), BotState::ClaimingSold);
    }
}

use crate::types::{CommandPriority, CommandType, QueuedCommand};
use parking_lot::RwLock;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{debug, info, warn};
use uuid::Uuid;

const BAZAAR_RECOMMENDATION_MAX_AGE_MS: u64 = 60_000; // 60 seconds
#[allow(dead_code)]
const COMMAND_TIMEOUT_MS: u64 = 30_000; // 30 seconds
/// Maximum number of queued commands (excluding the currently executing one).
/// When exceeded, low-priority commands are trimmed — but sell offers and AH
/// listings are always kept because they represent revenue opportunities.
const MAX_QUEUE_SIZE: usize = 5;

#[derive(Clone)]
pub struct CommandQueue {
    queue: Arc<RwLock<VecDeque<QueuedCommand>>>,
    current_command: Arc<RwLock<Option<QueuedCommand>>>,
    /// Notified whenever a new command is enqueued so the processor loop can
    /// wake up immediately instead of polling every 50 ms.
    notify: Arc<Notify>,
}

/// Expected profit of a queued buy, `target·0.965 − starting bid` (0 for
/// anything else).
fn buy_expected_profit(command_type: &CommandType) -> i64 {
    match command_type {
        CommandType::PurchaseAuction { flip } => {
            (flip.target as f64 * 0.965) as i64 - flip.starting_bid as i64
        }
        _ => 0,
    }
}

impl CommandQueue {
    pub fn new() -> Self {
        Self {
            queue: Arc::new(RwLock::new(VecDeque::new())),
            current_command: Arc::new(RwLock::new(None)),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Add a command to the queue.  If the queue exceeds `MAX_QUEUE_SIZE`,
    /// low-priority commands are trimmed — but sell offers, AH listings, and
    /// ManageOrders are never dropped because they represent revenue or are
    /// essential housekeeping.
    pub fn enqueue(
        &self,
        command_type: CommandType,
        priority: CommandPriority,
        interruptible: bool,
    ) -> Uuid {
        // `ClaimPurchasedItem` is an argument-free bulk sweep: it opens /ah, walks to
        // "Your Bids" and hits "Claim All", which drains EVERY pending purchase in one
        // go.  A second queued copy therefore has nothing left to claim and only
        // repeats the /ah -> Your Bids window churn.  On 2026-07-28 a redundant copy
        // fired 13 ms after the first completed, opened a window the server closed
        // 65 ms later, and clicked into it: Limbo, then a 30-day Watchdog ban
        // (#01E34397).  Collapse duplicates onto the pending one instead of queueing.
        // Returning the existing id keeps `await_queued_command` waiting on the real
        // command rather than an id that was never enqueued.
        if matches!(command_type, CommandType::ClaimPurchasedItem) {
            let existing = self
                .queue
                .read()
                .iter()
                .find(|c| matches!(c.command_type, CommandType::ClaimPurchasedItem))
                .map(|c| c.id);
            if let Some(existing_id) = existing {
                debug!(
                    "[Queue] Collapsed duplicate ClaimPurchasedItem onto pending {}",
                    existing_id
                );
                return existing_id;
            }
        }

        let id = Uuid::new_v4();
        let cmd = QueuedCommand {
            id,
            priority,
            command_type: command_type.clone(),
            queued_at: Instant::now(),
            interruptible,
        };

        let mut queue = self.queue.write();

        // Find insertion point based on priority. AH buys go ahead of every
        // other queued command, Critical ones included (manual panel actions,
        // listings, claims): a snipe is only worth anything in the first few
        // hundred ms, while those can run a moment later. Buys stay in arrival
        // order among themselves.
        // Among queued buys the most profitable goes first (expected profit
        // target·0.965 − price); equal profits keep arrival order. In a burst
        // the first flip received was tried first even when a later one was
        // worth far more.
        let is_buy = matches!(command_type, CommandType::PurchaseAuction { .. });
        let pos = if is_buy {
            let mine = buy_expected_profit(&command_type);
            queue
                .iter()
                .position(|c| match &c.command_type {
                    CommandType::PurchaseAuction { .. } => {
                        buy_expected_profit(&c.command_type) < mine
                    }
                    _ => true,
                })
                .unwrap_or(queue.len())
        } else {
            queue
                .iter()
                .position(|c| c.priority > priority)
                .unwrap_or(queue.len())
        };

        queue.insert(pos, cmd);

        // Enforce maximum queue size by removing low-priority droppable
        // commands from the back.  Important commands (sell offers, AH
        // listings and cancels, purchase claims, ManageOrders) are never dropped.
        while queue.len() > MAX_QUEUE_SIZE {
            // Find the last droppable (non-essential) command
            if let Some(drop_idx) = queue.iter().rposition(|c| {
                !matches!(
                    c.command_type,
                    CommandType::BazaarSellOrder { .. }
                        | CommandType::SellToAuction { .. }
                        | CommandType::ManageOrders { .. }
                        | CommandType::PurchaseAuction { .. }
                        // The panel has already answered "queued" for a cancel,
                        // and an unclaimed purchase is stock that isn't listed
                        // (neither may be dropped).
                        | CommandType::CancelAuction { .. }
                        | CommandType::ClaimPurchasedItem
                )
            }) {
                let dropped = queue.remove(drop_idx).unwrap();
                info!(
                    "[Queue] Trimmed excess command {:?} ({:?}) — queue over {} limit",
                    dropped.command_type.display_name(),
                    dropped.priority,
                    MAX_QUEUE_SIZE
                );
            } else {
                // All commands are essential — allow the queue to exceed the limit.
                break;
            }
        }

        drop(queue);

        // Wake the command processor loop so it picks up the new command immediately.
        self.notify.notify_one();

        debug!(
            "Enqueued command {:?} with priority {:?} at position {}",
            id, priority, pos
        );
        id
    }

    /// Get the next command without removing it
    pub fn peek(&self) -> Option<QueuedCommand> {
        // First check if there's a current command
        if let Some(current) = self.current_command.read().as_ref() {
            return Some(current.clone());
        }

        // Remove stale bazaar commands (older than 60 seconds)
        self.remove_stale_commands();

        self.queue.read().front().cloned()
    }

    /// Mark the current command as started
    pub fn start_current(&self) -> Option<QueuedCommand> {
        let mut queue = self.queue.write();
        if let Some(cmd) = queue.pop_front() {
            *self.current_command.write() = Some(cmd.clone());
            info!(
                "Starting command {:?} (priority: {:?})",
                cmd.id, cmd.priority
            );
            Some(cmd)
        } else {
            None
        }
    }

    /// Complete the current command
    pub fn complete_current(&self) {
        if let Some(cmd) = self.current_command.write().take() {
            info!("Completed command {:?}", cmd.id);
        }
    }

    /// Check if current command can be interrupted
    pub fn can_interrupt_current(&self) -> bool {
        self.current_command
            .read()
            .as_ref()
            .map(|c| c.interruptible)
            .unwrap_or(true)
    }

    /// Interrupt current command
    pub fn interrupt_current(&self) {
        if let Some(cmd) = self.current_command.write().take() {
            warn!("Interrupted command {:?}", cmd.id);
        }
    }

    /// Put the running command back at the front of the queue, behind any
    /// queued AH buys, with its id unchanged so `contains_command_id` waiters
    /// keep tracking it. Used to hold listings and claims out of the AH flip
    /// window while still letting a buy go first.
    pub fn requeue_current_behind_buys(&self) {
        // Released before the queue lock: start_current takes queue, then
        // current, and the opposite order here could deadlock the two.
        let taken = self.current_command.write().take();
        if let Some(cmd) = taken {
            let mut queue = self.queue.write();
            let pos = queue
                .iter()
                .position(|c| !matches!(c.command_type, CommandType::PurchaseAuction { .. }))
                .unwrap_or(queue.len());
            queue.insert(pos, cmd);
            drop(queue);
            self.notify.notify_one();
        }
    }

    /// Peek at the next command waiting in the queue (ignoring the
    /// currently-executing command).  Used by the processor loop to detect
    /// higher-priority commands that should preempt the running one.
    pub fn peek_queued(&self) -> Option<QueuedCommand> {
        self.queue.read().front().cloned()
    }

    /// True when an AH buy is waiting in the queue. The processor uses this to
    /// cut the inter-command rest short so a buy never sits through the
    /// anti-spam delay of the previous command. Only buys count: other Critical
    /// commands (e.g. a panel-triggered listing) must still respect the rest,
    /// or back-to-back listings risk "Sending packets too fast" kicks.
    pub fn critical_queued(&self) -> bool {
        self.queue
            .read()
            .front()
            .is_some_and(|c| matches!(c.command_type, CommandType::PurchaseAuction { .. }))
    }

    /// Clear all bazaar orders from queue
    pub fn clear_bazaar_orders(&self) {
        let mut queue = self.queue.write();
        queue.retain(|cmd| {
            !matches!(
                cmd.command_type,
                CommandType::BazaarBuyOrder { .. } | CommandType::BazaarSellOrder { .. }
            )
        });
        info!("Cleared all bazaar orders from queue");
    }

    /// Clear all commands from queue (matching TypeScript clearQueue)
    pub fn clear(&self) {
        let mut queue = self.queue.write();
        queue.clear();
        info!("Cleared all commands from queue");
    }

    /// Remove stale commands (bazaar orders older than 60 seconds)
    fn remove_stale_commands(&self) {
        let mut queue = self.queue.write();
        let now = Instant::now();
        let max_age = Duration::from_millis(BAZAAR_RECOMMENDATION_MAX_AGE_MS);

        let original_len = queue.len();
        queue.retain(|cmd| {
            let age = now.duration_since(cmd.queued_at);

            // Only remove stale bazaar commands
            if matches!(
                cmd.command_type,
                CommandType::BazaarBuyOrder { .. } | CommandType::BazaarSellOrder { .. }
            ) && age > max_age
            {
                debug!("Removing stale command {:?} (age: {:?})", cmd.id, age);
                false
            } else {
                true
            }
        });

        if queue.len() < original_len {
            info!(
                "Removed {} stale command(s) from queue",
                original_len - queue.len()
            );
        }
    }

    /// Get queue size
    pub fn len(&self) -> usize {
        self.queue.read().len()
    }

    /// Returns true if a ManageOrders command is already queued or currently
    /// executing.  Used to avoid duplicate ManageOrders runs that produce
    /// duplicate Hypixel chat messages and wasted GUI interactions.
    pub fn has_manage_orders(&self) -> bool {
        if let Some(ref cur) = *self.current_command.read() {
            if matches!(cur.command_type, CommandType::ManageOrders { .. }) {
                return true;
            }
        }
        self.queue
            .read()
            .iter()
            .any(|c| matches!(c.command_type, CommandType::ManageOrders { .. }))
    }

    /// Returns true if a ManageOrders command is waiting in the queue, not
    /// counting the running one: for a running ManageOrders (or a fill seen
    /// during it) that wants another pass, [`Self::has_manage_orders`] is
    /// always true.
    pub fn has_queued_manage_orders(&self) -> bool {
        self.queue
            .read()
            .iter()
            .any(|c| matches!(c.command_type, CommandType::ManageOrders { .. }))
    }

    /// Returns true if a ClaimSoldItem command is queued or currently executing.
    /// Used to coalesce repeated `collectAuctions` signals into a single claim.
    pub fn has_claim_sold(&self) -> bool {
        if let Some(ref cur) = *self.current_command.read() {
            if matches!(cur.command_type, CommandType::ClaimSoldItem) {
                return true;
            }
        }
        self.queue
            .read()
            .iter()
            .any(|c| matches!(c.command_type, CommandType::ClaimSoldItem))
    }

    /// Check if queue is empty
    pub fn is_empty(&self) -> bool {
        self.queue.read().is_empty() && self.current_command.read().is_none()
    }

    /// Returns true if a command with the given ID is still queued or currently executing.
    /// Used by the startup workflow to wait until a specific enqueued command has completed.
    pub fn contains_command_id(&self, id: &Uuid) -> bool {
        if let Some(ref cur) = *self.current_command.read() {
            if cur.id == *id {
                return true;
            }
        }
        self.queue.read().iter().any(|c| c.id == *id)
    }

    /// Returns a future that resolves when a new command is enqueued.
    /// Used by the command processor loop to sleep efficiently instead of
    /// polling every 50 ms.
    ///
    /// Callers should create and pin this future **before** checking the queue
    /// with `start_current()` to avoid missing notifications:
    /// ```ignore
    /// let notified = queue.notified();
    /// tokio::pin!(notified);
    /// if let Some(cmd) = queue.start_current() { /* process */ }
    /// else { notified.await; }
    /// ```
    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    /// Return a snapshot of the queue for the web panel.
    /// Includes the currently executing command (if any) followed by all
    /// queued commands, each described by its display name, priority, and age.
    pub fn queue_snapshot(&self) -> Vec<QueueEntry> {
        let mut entries = Vec::new();
        if let Some(ref cur) = *self.current_command.read() {
            entries.push(QueueEntry {
                display_name: cur.command_type.display_name().to_string(),
                priority: format!("{:?}", cur.priority),
                age_ms: cur.queued_at.elapsed().as_millis() as u64,
                executing: true,
            });
        }
        for cmd in self.queue.read().iter() {
            entries.push(QueueEntry {
                display_name: cmd.command_type.display_name().to_string(),
                priority: format!("{:?}", cmd.priority),
                age_ms: cmd.queued_at.elapsed().as_millis() as u64,
                executing: false,
            });
        }
        entries
    }
}

/// A single entry in the queue snapshot, serializable for the web API.
#[derive(Debug, Clone, serde::Serialize)]
pub struct QueueEntry {
    pub display_name: String,
    pub priority: String,
    pub age_ms: u64,
    pub executing: bool,
}

impl Default for CommandQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// For a command that leaves the bot Idle when it is done without ever going
/// busy, how long after the bot task finished it the queue may move on while a
/// buy waits. `None` for everything else (wait for busy, or 250 ms).
///
/// A chat line or `/tip` opens no window (75 ms: the chat packet goes out on
/// the next ECS pass, so the buy's raw `/viewauction` cannot overtake it).
/// Orders, the cookie check and a purchase only stay Idle when they returned
/// without sending anything (order limit, duplicate, cookie check off, a
/// skipped flip). Chat commands that open windows (`/ah`, `/viewauction`, …)
/// are not on the list.
pub fn never_busy_settle(command: &CommandType) -> Option<Duration> {
    match command {
        CommandType::SendChat { message } => {
            let m = message.trim_start();
            let tip = m.get(..4).is_some_and(|h| h.eq_ignore_ascii_case("/tip"))
                && m[4..].chars().next().is_none_or(char::is_whitespace);
            (!m.starts_with('/') || tip).then_some(Duration::from_millis(75))
        }
        CommandType::BazaarBuyOrder { .. }
        | CommandType::BazaarSellOrder { .. }
        | CommandType::CheckCookie
        | CommandType::PurchaseAuction { .. } => Some(Duration::from_millis(50)),
        _ => None,
    }
}

/// Whether a never-busy command is done: the bot task finished it at least
/// `settle` ago (`executed_since`, `None` while it runs).
pub fn never_busy_done(settle: Option<Duration>, executed_since: Option<Duration>) -> bool {
    matches!((settle, executed_since), (Some(settle), Some(since)) if since >= settle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_bazaar_buy() -> CommandType {
        CommandType::BazaarBuyOrder {
            item_name: "Coal".into(),
            item_tag: None,
            amount: 64,
            price_per_unit: 10.0,
        }
    }

    fn dummy_purchase_auction() -> CommandType {
        use crate::types::Flip;
        CommandType::PurchaseAuction {
            flip: Flip {
                item_name: "Diamond".into(),
                starting_bid: 800,
                target: 1000,
                finder: Some("SNIPER".into()),
                profit_perc: None,
                purchase_at_ms: None,
                uuid: Some("abc".into()),
                list_at: None,
                received_at: None,
            },
        }
    }

    fn buy(name: &str, bid: u64, target: u64) -> CommandType {
        use crate::types::Flip;
        CommandType::PurchaseAuction {
            flip: Flip {
                item_name: name.into(),
                starting_bid: bid,
                target,
                finder: None,
                profit_perc: None,
                purchase_at_ms: None,
                uuid: None,
                list_at: None,
                received_at: None,
            },
        }
    }

    fn names(q: &CommandQueue) -> Vec<String> {
        q.queue
            .read()
            .iter()
            .map(|c| match &c.command_type {
                CommandType::PurchaseAuction { flip } => flip.item_name.clone(),
                other => other.display_name().to_string(),
            })
            .collect()
    }

    #[test]
    fn buys_queue_most_profitable_first_ahead_of_other_work() {
        let q = CommandQueue::new();
        q.enqueue(CommandType::ClaimSoldItem, CommandPriority::High, false);
        q.enqueue(
            buy("small", 1_000_000, 3_000_000),
            CommandPriority::Critical,
            false,
        ); // ~1.9M
        q.enqueue(
            buy("big", 10_000_000, 40_000_000),
            CommandPriority::Critical,
            false,
        ); // ~28.6M
        q.enqueue(
            buy("small2", 1_000_000, 3_000_000),
            CommandPriority::Critical,
            false,
        ); // tie: after "small"
        assert_eq!(
            names(&q),
            vec!["big", "small", "small2", "claiming sold item"]
        );
    }

    #[test]
    fn requeued_command_keeps_its_id_and_goes_behind_buys() {
        let q = CommandQueue::new();
        let id = q.enqueue(CommandType::ClaimSoldItem, CommandPriority::High, false);
        let started = q.start_current().unwrap();
        assert_eq!(started.id, id);
        q.enqueue(
            buy("flip", 1_000_000, 3_000_000),
            CommandPriority::Critical,
            false,
        );
        q.requeue_current_behind_buys();
        assert!(q.contains_command_id(&id));
        assert_eq!(names(&q), vec!["flip", "claiming sold item"]);
        assert!(q.critical_queued());
    }

    #[test]
    fn a_full_queue_keeps_cancels_and_purchase_claims() {
        let q = CommandQueue::new();
        q.enqueue(
            CommandType::CancelAuction {
                item_name: "Squid".into(),
                starting_bid: 34_300_000,
            },
            CommandPriority::Critical,
            false,
        );
        q.enqueue(
            CommandType::ClaimPurchasedItem,
            CommandPriority::Normal,
            false,
        );
        for _ in 0..MAX_QUEUE_SIZE {
            q.enqueue(dummy_manage_orders(), CommandPriority::High, false);
        }
        // Over the limit only a droppable command goes.
        q.enqueue(dummy_bazaar_buy(), CommandPriority::Normal, true);
        let left = q.queue.read();
        assert!(left
            .iter()
            .any(|c| matches!(c.command_type, CommandType::CancelAuction { .. })));
        assert!(left
            .iter()
            .any(|c| matches!(c.command_type, CommandType::ClaimPurchasedItem)));
        assert!(!left
            .iter()
            .any(|c| matches!(c.command_type, CommandType::BazaarBuyOrder { .. })));
    }

    #[test]
    fn critical_priority_comes_before_normal() {
        let q = CommandQueue::new();
        // Enqueue a normal-priority bazaar buy
        q.enqueue(dummy_bazaar_buy(), CommandPriority::Normal, true);
        // Enqueue a critical-priority AH flip
        q.enqueue(dummy_purchase_auction(), CommandPriority::Critical, false);

        // Critical should be at front
        let front = q.peek().unwrap();
        assert_eq!(front.priority, CommandPriority::Critical);
    }

    #[test]
    fn peek_queued_ignores_current_command() {
        let q = CommandQueue::new();
        // Enqueue two commands
        q.enqueue(dummy_bazaar_buy(), CommandPriority::Normal, true);
        q.enqueue(dummy_purchase_auction(), CommandPriority::Critical, false);

        // Start current (pops the Critical one since it's first)
        let started = q.start_current().unwrap();
        assert_eq!(started.priority, CommandPriority::Critical);

        // peek_queued should return the remaining Normal command, not the
        // currently-executing Critical one
        let next = q.peek_queued().unwrap();
        assert_eq!(next.priority, CommandPriority::Normal);
    }

    #[test]
    fn critical_queued_sees_only_waiting_buys() {
        let q = CommandQueue::new();
        assert!(!q.critical_queued());
        q.enqueue(dummy_bazaar_buy(), CommandPriority::Normal, true);
        assert!(!q.critical_queued());
        q.enqueue(dummy_purchase_auction(), CommandPriority::Critical, false);
        assert!(q.critical_queued());
        // once the buy is running it is no longer "waiting"
        let _ = q.start_current();
        assert!(!q.critical_queued());
    }

    #[test]
    fn buy_jumps_ahead_of_other_critical_commands() {
        let q = CommandQueue::new();
        q.enqueue(dummy_manage_orders(), CommandPriority::Critical, false);
        q.enqueue(dummy_bazaar_buy(), CommandPriority::Normal, true);
        q.enqueue(dummy_purchase_auction(), CommandPriority::Critical, false);
        let first = q.start_current().unwrap();
        assert!(matches!(
            first.command_type,
            CommandType::PurchaseAuction { .. }
        ));
    }

    #[test]
    fn buys_keep_arrival_order_among_themselves() {
        let q = CommandQueue::new();
        let first = q.enqueue(dummy_purchase_auction(), CommandPriority::Critical, false);
        let second = q.enqueue(dummy_purchase_auction(), CommandPriority::Critical, false);
        assert_eq!(q.start_current().unwrap().id, first);
        q.complete_current();
        assert_eq!(q.start_current().unwrap().id, second);
    }

    #[test]
    fn other_critical_commands_do_not_cut_the_rest_short() {
        let q = CommandQueue::new();
        q.enqueue(dummy_manage_orders(), CommandPriority::Critical, false);
        assert!(!q.critical_queued());
    }

    #[test]
    fn peek_queued_returns_none_when_empty() {
        let q = CommandQueue::new();
        q.enqueue(dummy_bazaar_buy(), CommandPriority::Normal, true);
        let _ = q.start_current(); // pop it
        assert!(q.peek_queued().is_none());
    }

    #[test]
    fn interrupt_clears_current_command() {
        let q = CommandQueue::new();
        q.enqueue(dummy_bazaar_buy(), CommandPriority::Normal, true);
        let started = q.start_current().unwrap();
        assert!(started.interruptible);
        assert!(q.can_interrupt_current());

        q.interrupt_current();
        // After interruption, there is no current command
        assert!(q.is_empty());
    }

    fn dummy_manage_orders() -> CommandType {
        CommandType::ManageOrders {
            cancel_open: false,
            target_item: None,
        }
    }

    #[test]
    fn has_manage_orders_detects_queued() {
        let q = CommandQueue::new();
        assert!(!q.has_manage_orders());

        q.enqueue(dummy_bazaar_buy(), CommandPriority::Normal, true);
        assert!(!q.has_manage_orders());

        q.enqueue(dummy_manage_orders(), CommandPriority::Normal, false);
        assert!(q.has_manage_orders());
        assert!(q.has_queued_manage_orders());
    }

    #[test]
    fn has_manage_orders_detects_running() {
        let q = CommandQueue::new();
        q.enqueue(dummy_manage_orders(), CommandPriority::High, false);
        assert!(q.has_manage_orders());

        // Start executing it — should still be detected as current
        let _ = q.start_current();
        assert!(q.has_manage_orders());
        // The running one leaves room for a follow-up pass.
        assert!(!q.has_queued_manage_orders());

        // Complete it — should no longer be detected
        q.complete_current();
        assert!(!q.has_manage_orders());
    }

    #[test]
    fn never_busy_commands_finish_early_only_once_the_bot_ran_them() {
        let chat = |m: &str| CommandType::SendChat { message: m.into() };
        assert_eq!(
            never_busy_settle(&chat("/tip all")),
            Some(Duration::from_millis(75))
        );
        assert_eq!(
            never_busy_settle(&chat("/TIP")),
            Some(Duration::from_millis(75))
        );
        assert_eq!(
            never_busy_settle(&chat("gg")),
            Some(Duration::from_millis(75))
        );
        // Window-opening chat commands wait for busy or 250 ms as before.
        assert_eq!(never_busy_settle(&chat("/viewauction abc")), None);
        assert_eq!(never_busy_settle(&chat("/ah")), None);
        assert_eq!(never_busy_settle(&chat("/tipsy")), None);
        assert_eq!(never_busy_settle(&CommandType::ClaimSoldItem), None);
        assert_eq!(
            never_busy_settle(&CommandType::CheckCookie),
            Some(Duration::from_millis(50))
        );
        assert_eq!(
            never_busy_settle(&dummy_bazaar_buy()),
            Some(Duration::from_millis(50))
        );

        let settle = Some(Duration::from_millis(75));
        assert!(!never_busy_done(settle, None));
        assert!(!never_busy_done(settle, Some(Duration::from_millis(74))));
        assert!(never_busy_done(settle, Some(Duration::from_millis(75))));
        assert!(!never_busy_done(None, Some(Duration::from_secs(1))));
    }
}

//! Coflnet "challenge" flips: real auctions Coflnet overvalues on purpose.
//!
//! When an account receives flips without buying, Coflnet may send it a real
//! auction with a target raised by `max(minProfit, 15M) × 0.2–1.2`
//! (`SkyModCommands` `CircumventTracker.cs`). Five seconds later a Coflnet
//! dialog says "The auction for X was overvalued on purpose … you may want to
//! sell at/under Y", and five seconds after that macro clients get the same
//! flip again with `target = startingBid`.
//!
//! The bot must not buy such a flip once it is known, and an item already
//! bought from one must not be listed at the fake target, or it sits on the
//! AH unsold. This module remembers both signals:
//! - a second flip for an auction uuid with a lower target (the correction);
//! - the dialog, but only from Coflnet itself. The same text also shows up in
//!   Coflnet's public chat when another player pastes theirs ("[Chat] <player>:
//!   … The auction for Grizzly Salmon was overvalued …"), and
//!   that must not lower our prices.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::Mutex;

/// Coflnet sends the correction ten seconds after the flip; wait a bit more
/// than that before pricing a listing of a freshly bought item.
pub const CORRECTION_SETTLE: Duration = Duration::from_secs(12);
/// A dialog names an item, not an auction: it only counts for a flip
/// received at most this long before it (Coflnet sends it 5 s after the
/// flip), so another flip of the same item a minute earlier is not hit.
const DIALOG_MATCH_WINDOW: Duration = Duration::from_secs(20);
/// How long flips, corrections and dialogs are remembered.
const MEMORY: Duration = Duration::from_secs(6 * 60 * 60);
/// At most this many auction uuids are remembered.
const MAX_SEEN: usize = 4096;

/// What a flip message means for an auction uuid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlipObservation {
    /// First flip for this auction.
    First,
    /// Same auction again, target not lowered.
    Repeat,
    /// Same auction again with a lower target: Coflnet corrected it.
    Correction {
        item_name: String,
        previous_target: u64,
        corrected_target: u64,
    },
    /// This auction was corrected earlier.
    AlreadyCorrected,
}

/// Why a flip counts as a challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChallengeFlag {
    /// Corrected target from Coflnet's second flip, when it came.
    pub corrected_target: Option<u64>,
    /// Target of the first flip, when the correction came.
    pub previous_target: Option<u64>,
    /// "sell at/under" price from the dialog, when it came.
    pub dialog_estimate: Option<u64>,
}

impl ChallengeFlag {
    /// One line for the log.
    pub fn describe(&self) -> String {
        match (
            self.previous_target,
            self.corrected_target,
            self.dialog_estimate,
        ) {
            (Some(p), Some(c), _) => format!("Coflnet corrected its target from {} to {}", p, c),
            (_, _, Some(e)) => format!(
                "Coflnet said it was overvalued on purpose (sell at/under {})",
                e
            ),
            _ => "Coflnet said it was overvalued on purpose".to_string(),
        }
    }
}

struct SeenFlip {
    target: u64,
    starting_bid: u64,
    at: Instant,
}

struct Corrected {
    previous_target: u64,
    corrected_target: u64,
    at: Instant,
}

struct Dialog {
    item_key: String,
    estimate: Option<u64>,
    at: Instant,
}

/// Remembered flips, corrections and dialogs. Pure: every method takes `now`.
#[derive(Default)]
pub struct ChallengeTracker {
    seen: HashMap<String, SeenFlip>,
    order: VecDeque<String>,
    corrected: HashMap<String, Corrected>,
    dialogs: Vec<Dialog>,
}

/// Whether `target` corrects a flip first sent with `previous`: Coflnet's
/// correction sets the target to the starting bid, a flip no finder sends
/// (no profit). Only that counts: another socket or finder may well estimate
/// the same auction lower.
fn is_correction(previous: u64, target: u64, starting_bid: u64) -> bool {
    target < previous && target <= starting_bid
}

impl ChallengeTracker {
    /// Record a flip message, duplicates included (call it before deduping).
    pub fn observe_flip(
        &mut self,
        uuid: &str,
        item_name: &str,
        starting_bid: u64,
        target: u64,
        now: Instant,
    ) -> FlipObservation {
        self.expire(now);
        if self.corrected.contains_key(uuid) {
            return FlipObservation::AlreadyCorrected;
        }
        if let Some(seen) = self.seen.get(uuid) {
            if is_correction(seen.target, target, starting_bid.max(seen.starting_bid)) {
                let previous_target = seen.target;
                self.corrected.insert(
                    uuid.to_string(),
                    Corrected {
                        previous_target,
                        corrected_target: target,
                        at: now,
                    },
                );
                return FlipObservation::Correction {
                    item_name: item_name.to_string(),
                    previous_target,
                    corrected_target: target,
                };
            }
            return FlipObservation::Repeat;
        }
        self.seen.insert(
            uuid.to_string(),
            SeenFlip {
                target,
                starting_bid,
                at: now,
            },
        );
        self.order.push_back(uuid.to_string());
        while self.order.len() > MAX_SEEN {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        FlipObservation::First
    }

    /// Record Coflnet's "was overvalued on purpose" dialog for an item.
    pub fn note_dialog(&mut self, item_name: &str, estimate: Option<u64>, now: Instant) {
        self.expire(now);
        self.dialogs.push(Dialog {
            item_key: item_key(item_name),
            estimate,
            at: now,
        });
    }

    /// Whether the flip for auction `uuid` (item `item_name`, received at
    /// `received_at`) has been flagged as a challenge since.
    pub fn flag(
        &self,
        uuid: Option<&str>,
        item_name: &str,
        received_at: Instant,
    ) -> Option<ChallengeFlag> {
        let corrected = uuid.and_then(|u| self.corrected.get(u));
        // Runs before every /viewauction: no name work unless a dialog exists.
        let dialog = if self.dialogs.is_empty() {
            None
        } else {
            let key = item_key(item_name);
            self.dialogs.iter().rev().find(|d| {
                d.item_key == key
                    && d.at >= received_at
                    && d.at.duration_since(received_at) <= DIALOG_MATCH_WINDOW
            })
        };
        if corrected.is_none() && dialog.is_none() {
            return None;
        }
        Some(ChallengeFlag {
            corrected_target: corrected.map(|c| c.corrected_target),
            previous_target: corrected.map(|c| c.previous_target),
            dialog_estimate: dialog.and_then(|d| d.estimate),
        })
    }

    /// Highest price to list an item bought from a challenge flip at, or
    /// `None` when the flip was not one. The corrected target (the starting
    /// bid, i.e. about what we paid) or, when it is higher, the dialog's "sell
    /// at/under" price.
    pub fn listing_cap(
        &self,
        uuid: Option<&str>,
        item_name: &str,
        received_at: Instant,
        buy_price: u64,
    ) -> Option<(u64, ChallengeFlag)> {
        let flag = self.flag(uuid, item_name, received_at)?;
        let base = flag.corrected_target.unwrap_or(buy_price);
        let cap = base.max(flag.dialog_estimate.unwrap_or(0));
        (cap > 0).then_some((cap, flag))
    }

    fn expire(&mut self, now: Instant) {
        let fresh = |at: Instant| now.saturating_duration_since(at) <= MEMORY;
        self.corrected.retain(|_, c| fresh(c.at));
        self.dialogs.retain(|d| fresh(d.at));
        while let Some(front) = self.order.front() {
            match self.seen.get(front) {
                Some(s) if fresh(s.at) => break,
                _ => {
                    let old = self.order.pop_front().unwrap_or_default();
                    self.seen.remove(&old);
                }
            }
        }
    }
}

/// Comparable item name: no colour codes, no leading "3x ", no Coflnet
/// markers at the end (".", "!", "-us"), lowercase.
pub fn item_key(name: &str) -> String {
    let clean = crate::utils::remove_minecraft_colors(name);
    let mut s = clean.trim();
    if let Some((count, rest)) = s.split_once("x ") {
        if !count.is_empty() && count.chars().all(|c| c.is_ascii_digit()) {
            s = rest.trim_start();
        }
    }
    loop {
        let before = s.len();
        s = s.trim_end().trim_end_matches(['.', '!']);
        if let Some(stripped) = s.strip_suffix("-us") {
            s = stripped;
        }
        if s.len() == before {
            break;
        }
    }
    s.trim().to_lowercase()
}

/// Coin amount as Coflnet prints it: "402K", "47.1M", "1.2B", "1,980".
pub fn parse_coins(text: &str) -> Option<u64> {
    let t = text.trim().replace(',', "");
    let (num, factor) = match t.chars().last()? {
        'k' | 'K' => (&t[..t.len() - 1], 1e3),
        'm' | 'M' => (&t[..t.len() - 1], 1e6),
        'b' | 'B' => (&t[..t.len() - 1], 1e9),
        _ => (t.as_str(), 1.0),
    };
    let value: f64 = num.trim().parse().ok()?;
    (value.is_finite() && value >= 0.0).then(|| (value * factor).round() as u64)
}

/// The item and "sell at/under" price of Coflnet's challenge dialog, or
/// `None` for any other chat. `parts` are the segments of ONE chat message;
/// the first must be Coflnet's own "[Coflnet]" prefix, so a player pasting a
/// dialog into Coflnet's chat ("[Chat] name: …") does not count.
pub fn parse_dialog(parts: &[&str]) -> Option<(String, Option<u64>)> {
    let prefix = crate::utils::remove_minecraft_colors(parts.first()?);
    if !prefix.trim_start().starts_with("[Coflnet]") {
        return None;
    }
    let text: String = parts
        .iter()
        .map(|p| crate::utils::remove_minecraft_colors(p))
        .collect();
    let start = text.find("The auction for ")? + "The auction for ".len();
    let end = start + text[start..].find(" was overvalued on purpose")?;
    let item = text[start..end].trim();
    if item.is_empty() {
        return None;
    }
    let estimate = text.find("sell at/under ").and_then(|i| {
        let rest = &text[i + "sell at/under ".len()..];
        let word = rest
            .split(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("")
            .trim_end_matches(['.', ',']);
        parse_coins(word)
    });
    Some((item.to_string(), estimate))
}

static TRACKER: Lazy<Mutex<ChallengeTracker>> = Lazy::new(Default::default);

/// [`ChallengeTracker::observe_flip`] on the process-wide tracker.
pub fn observe_flip(
    uuid: &str,
    item_name: &str,
    starting_bid: u64,
    target: u64,
) -> FlipObservation {
    TRACKER
        .lock()
        .observe_flip(uuid, item_name, starting_bid, target, Instant::now())
}

/// Feed one Coflnet chat message (its segments). Returns the item when it was
/// the challenge dialog.
pub fn note_cofl_chat(parts: &[&str]) -> Option<(String, Option<u64>)> {
    let (item, estimate) = parse_dialog(parts)?;
    TRACKER.lock().note_dialog(&item, estimate, Instant::now());
    Some((item, estimate))
}

/// [`ChallengeTracker::flag`] on the process-wide tracker.
pub fn flag(uuid: Option<&str>, item_name: &str, received_at: Instant) -> Option<ChallengeFlag> {
    TRACKER.lock().flag(uuid, item_name, received_at)
}

/// [`ChallengeTracker::listing_cap`] on the process-wide tracker.
pub fn listing_cap(
    uuid: Option<&str>,
    item_name: &str,
    received_at: Instant,
    buy_price: u64,
) -> Option<(u64, ChallengeFlag)> {
    TRACKER
        .lock()
        .listing_cap(uuid, item_name, received_at, buy_price)
}

/// How much longer to wait before pricing a listing of an item whose flip
/// arrived `flip_age` ago, so a correction still on its way can arrive.
pub fn settle_wait(flip_age: Duration) -> Duration {
    CORRECTION_SETTLE.saturating_sub(flip_age)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn second_flip_with_starting_bid_target_is_a_correction() {
        let mut t = ChallengeTracker::default();
        let t0 = Instant::now();
        assert_eq!(
            t.observe_flip(UUID, "§6Grizzly Salmon", 350_000, 11_100_000, t0),
            FlipObservation::First
        );
        assert_eq!(
            t.observe_flip(
                UUID,
                "§6Grizzly Salmon",
                350_000,
                350_000,
                t0 + Duration::from_secs(10)
            ),
            FlipObservation::Correction {
                item_name: "§6Grizzly Salmon".into(),
                previous_target: 11_100_000,
                corrected_target: 350_000,
            }
        );
        assert_eq!(
            t.observe_flip(
                UUID,
                "§6Grizzly Salmon",
                350_000,
                11_100_000,
                t0 + Duration::from_secs(11)
            ),
            FlipObservation::AlreadyCorrected
        );
        let flag = t.flag(Some(UUID), "Grizzly Salmon", t0).unwrap();
        assert_eq!(flag.corrected_target, Some(350_000));
        assert_eq!(flag.previous_target, Some(11_100_000));
    }

    #[test]
    fn a_plain_repeat_or_small_change_is_not_a_correction() {
        let mut t = ChallengeTracker::default();
        let t0 = Instant::now();
        t.observe_flip(UUID, "Hyperion", 500_000_000, 560_000_000, t0);
        assert_eq!(
            t.observe_flip(UUID, "Hyperion", 500_000_000, 560_000_000, t0),
            FlipObservation::Repeat
        );
        // Lower but still above the starting bid: another estimate, not a correction.
        assert_eq!(
            t.observe_flip(UUID, "Hyperion", 500_000_000, 532_000_000, t0),
            FlipObservation::Repeat
        );
        assert_eq!(
            t.observe_flip(UUID, "Hyperion", 500_000_000, 501_000_000, t0),
            FlipObservation::Repeat
        );
        assert!(t.flag(Some(UUID), "Hyperion", t0).is_none());
    }

    #[test]
    fn dialog_flags_a_flip_received_shortly_before_it() {
        let mut t = ChallengeTracker::default();
        let t0 = Instant::now();
        t.note_dialog(
            "Snowflake Dye",
            Some(47_100_000),
            t0 + Duration::from_secs(5),
        );
        let flag = t.flag(None, "§6Snowflake Dye§8.", t0).unwrap();
        assert_eq!(flag.dialog_estimate, Some(47_100_000));
        // A flip received after the dialog is not the challenge.
        assert!(t
            .flag(None, "Snowflake Dye", t0 + Duration::from_secs(6))
            .is_none());
        // Nor one received long before it.
        let mut t = ChallengeTracker::default();
        t.note_dialog(
            "Snowflake Dye",
            Some(47_100_000),
            t0 + Duration::from_secs(25),
        );
        assert!(t.flag(None, "Snowflake Dye", t0).is_none());
    }

    #[test]
    fn listing_cap_uses_the_corrected_target_or_the_higher_dialog_price() {
        let mut t = ChallengeTracker::default();
        let t0 = Instant::now();
        t.observe_flip(UUID, "Snowflake Dye", 40_000_000, 57_600_000, t0);
        // Dialog only: capped at its price (above what we paid).
        t.note_dialog(
            "Snowflake Dye",
            Some(47_100_000),
            t0 + Duration::from_secs(5),
        );
        assert_eq!(
            t.listing_cap(Some(UUID), "Snowflake Dye", t0, 40_000_000)
                .map(|c| c.0),
            Some(47_100_000)
        );
        // Correction too: the dialog price is still the higher one.
        t.observe_flip(
            UUID,
            "Snowflake Dye",
            40_000_000,
            40_000_000,
            t0 + Duration::from_secs(10),
        );
        assert_eq!(
            t.listing_cap(Some(UUID), "Snowflake Dye", t0, 40_000_000)
                .map(|c| c.0),
            Some(47_100_000)
        );
        // Dialog price below the buy (the 2200-coin placeholder): the corrected target wins.
        let mut t = ChallengeTracker::default();
        t.observe_flip(UUID, "Vinerip Lasso", 300_000, 16_300_000, t0);
        t.note_dialog("Vinerip Lasso", Some(1_980), t0 + Duration::from_secs(5));
        t.observe_flip(
            UUID,
            "Vinerip Lasso",
            300_000,
            300_000,
            t0 + Duration::from_secs(10),
        );
        assert_eq!(
            t.listing_cap(Some(UUID), "Vinerip Lasso", t0, 300_000)
                .map(|c| c.0),
            Some(300_000)
        );
        // Not a challenge: no cap.
        assert!(t.listing_cap(Some("other"), "Hyperion", t0, 1).is_none());
    }

    #[test]
    fn dialog_is_only_trusted_from_coflnet_itself() {
        let own = [
            "[§1C§6oflnet§f]§7: ",
            "Hello there,",
            "\n",
            "§eSorry to disturb you, but we have noticed you didn't buy any flips in a while.",
            "\n",
            "The auction for Grizzly Salmon was overvalued on purpose to check who would buy it.",
            "\n",
            "It is §cNOT worth the §611.1M coins §7you may want to sell at/under §6402K.",
        ];
        assert_eq!(
            parse_dialog(&own),
            Some(("Grizzly Salmon".to_string(), Some(402_000)))
        );
        // Another player pasting theirs into Coflnet's chat.
        let pasted = [
            "[§1C§6hat§f] §2SomePlayer§f: ",
            "§f[Coflnet]: Hello there,\nThe auction for Grizzly Salmon was overvalued on purpose to check who would buy it.\nIt is NOT worth the 11.1M coins you may want to sell at/under 402K.",
        ];
        assert_eq!(parse_dialog(&pasted), None);
        // The blacklist variant has no price.
        let shit = [
            "[§1C§6oflnet§f]§7: ",
            "The auction for Scarf's Studies was overvalued on purpose because you were blacklisted as punishment for abuse.",
        ];
        assert_eq!(
            parse_dialog(&shit),
            Some(("Scarf's Studies".to_string(), None))
        );
        assert_eq!(
            parse_dialog(&["[§1C§6oflnet§f]§7: ", "Flips in 10 seconds"]),
            None
        );
    }

    #[test]
    fn item_keys_ignore_colours_counts_and_coflnet_markers() {
        assert_eq!(
            item_key("§6Ancient Necron's Chestplate ✪✪✪✪✪§8."),
            "ancient necron's chestplate ✪✪✪✪✪"
        );
        assert_eq!(
            item_key("Ancient Skeleton Master Chestplate ✪✪✪✪✪-us!"),
            "ancient skeleton master chestplate ✪✪✪✪✪"
        );
        assert_eq!(
            item_key("§710x §aToken of the Century"),
            "token of the century"
        );
        assert_eq!(item_key("§5Runebook§7-us"), "runebook");
        assert_eq!(item_key("Max Spider"), "max spider");
    }

    #[test]
    fn coin_amounts_parse_like_coflnet_prints_them() {
        assert_eq!(parse_coins("402K"), Some(402_000));
        assert_eq!(parse_coins("47.1M"), Some(47_100_000));
        assert_eq!(parse_coins("1.2B"), Some(1_200_000_000));
        assert_eq!(parse_coins("1,980"), Some(1_980));
        assert_eq!(parse_coins("coins"), None);
    }

    #[test]
    fn listings_wait_out_the_correction() {
        assert_eq!(settle_wait(Duration::from_secs(2)), Duration::from_secs(10));
        assert_eq!(settle_wait(Duration::from_secs(30)), Duration::ZERO);
    }
}

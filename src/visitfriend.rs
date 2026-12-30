//! "Flip on a friend's island" — process-wide state for the `visitfriend`
//! config option.
//!
//! When `visitfriend` names a friend's IGN, every place that would send the bot
//! to its OWN island (`/is`) instead sends it to that friend's island via
//! `/visit <friend>` followed by a click on the "Visit player island"
//! ender-eye in the visit GUI. The friend's island becomes the bot's default
//! "home" so the AFK / stall guards return it there rather than teleporting it
//! back to its own island.
//!
//! If the friend has guest visits disabled, Hypixel answers the visit click
//! with "Couldn't warp you!" / "This island doesn't allow everyone to guest!".
//! In that case the feature is disabled for the rest of the session (the bot
//! flips on its own island instead) and a webhook is sent.
//!
//! Modelled after the module-global `REMOVE_DRILL_PARTS` flag: set once from
//! config at startup, read from both the bot event loop and `main.rs`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use std::time::Instant;

/// Configured friend IGN, or `None` when the feature is off.
static FRIEND: RwLock<Option<String>> = RwLock::new(None);
/// Set true when the friend's island refuses the bot; it then falls back to its
/// own island until the next process restart.
static DISABLED_FOR_SESSION: AtomicBool = AtomicBool::new(false);
/// Monotonic time of the most recent `/visit` attempt. The chat-failure
/// detector only reacts to warp failures that follow a visit we initiated, so a
/// stray "Couldn't warp you!" from an unrelated command can't disable the
/// feature.
static LAST_ATTEMPT: RwLock<Option<Instant>> = RwLock::new(None);

/// Apply the config value at startup. An empty / whitespace-only string turns
/// the feature off. Also resets the per-session disable + attempt state so a
/// restart starts clean.
pub fn configure(friend: Option<String>) {
    let normalized = friend
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Ok(mut f) = FRIEND.write() {
        *f = normalized.clone();
    }
    DISABLED_FOR_SESSION.store(false, Ordering::Relaxed);
    if let Ok(mut a) = LAST_ATTEMPT.write() {
        *a = None;
    }
    if let Some(name) = normalized {
        tracing::info!("[VisitFriend] Enabled — flipping on {}'s island", name);
    }
}

/// The configured friend IGN regardless of the session-disable state (for
/// messages / webhooks). `None` when the feature is off.
pub fn configured_friend() -> Option<String> {
    FRIEND.read().ok().and_then(|f| f.clone())
}

/// The friend whose island the bot should currently go to: `Some(name)` only
/// when the feature is configured AND not disabled for this session. This is the
/// single decision point for "`/visit <friend>` vs `/is`".
pub fn active_friend() -> Option<String> {
    if DISABLED_FOR_SESSION.load(Ordering::Relaxed) {
        return None;
    }
    configured_friend()
}

/// Disable the friend visit for the rest of this session (island refused us).
pub fn disable_for_session() {
    DISABLED_FOR_SESSION.store(true, Ordering::Relaxed);
}

/// Recognize the chat lines Hypixel sends when a `/visit` cannot land on the
/// friend's island: guest visits disabled, the island is full, the player is
/// offline / not on their island, or the warp was refused. Matching is
/// case-insensitive and runs on the color-stripped chat line.
///
/// This replaces the old two-string check, which missed offline / unavailable
/// island replies. When one was missed the island guard kept treating the bot
/// as off-home and bounced it through `/lobby` → `/play sb` (the SkyBlock Hub)
/// in a loop instead of falling back to its own island.
pub fn is_visit_failure_message(clean: &str) -> bool {
    // A player quoting a refusal in public or private chat is not a warp failure.
    if clean.contains(": ") && !clean.starts_with("Couldn't warp") {
        return false;
    }
    let message = clean.to_lowercase();
    const PHRASES: &[&str] = &[
        "doesn't allow everyone to guest",
        "doesn\u{2019}t allow everyone to guest",
        "does not allow everyone to guest",
        "couldn't warp you",
        "could not warp you",
        "couldn't warp",
        "failed to warp",
        "servers_did_not_accept",
        "servers did not accept",
        "you can't visit",
        "you cannot visit",
        "unable to visit",
        "failed to visit",
        "visit failed",
        "no permission to visit",
        "don't have permission to visit",
        "do not have permission to visit",
        "not on their island",
        "isn't on their island",
        "not on their private island",
        "island is not available",
        "island isn't available",
        "island is currently unavailable",
        "island currently unavailable",
        "island is full",
        "island is currently full",
        "island you're trying to visit is full",
        "island has reached the maximum",
        "maximum number of guests",
        "too many guests",
        "couldn't find a player",
        "could not find a player",
        "couldn't find that player",
        "player not found",
        "is not online",
        "isn't online",
    ];
    PHRASES.iter().any(|phrase| message.contains(phrase))
}

/// Record that a `/visit` was just attempted.
pub fn note_attempt() {
    if let Ok(mut a) = LAST_ATTEMPT.write() {
        *a = Some(Instant::now());
    }
}

/// True when a `/visit` was attempted within the last `within_secs` seconds.
pub fn recently_attempted(within_secs: u64) -> bool {
    LAST_ATTEMPT
        .read()
        .ok()
        .and_then(|a| *a)
        .map(|t| t.elapsed().as_secs() <= within_secs)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Single test: these functions share process-global state, so exercising
    // the whole lifecycle in one test avoids races with a parallel test.
    #[test]
    fn lifecycle() {
        // Empty / whitespace turns the feature off.
        configure(Some("   ".to_string()));
        assert!(configured_friend().is_none());
        assert!(active_friend().is_none());

        // Configured → active.
        configure(Some(" Notch ".to_string()));
        assert_eq!(configured_friend().as_deref(), Some("Notch"));
        assert_eq!(active_friend().as_deref(), Some("Notch"));

        // Refused this session → still configured, but not active.
        disable_for_session();
        assert!(active_friend().is_none());
        assert_eq!(configured_friend().as_deref(), Some("Notch"));

        // Reconfiguring (e.g. a restart) clears the session-disable.
        configure(Some("Notch".to_string()));
        assert_eq!(active_friend().as_deref(), Some("Notch"));

        // Attempt tracking.
        note_attempt();
        assert!(recently_attempted(5));

        // Reset to off so this global state doesn't leak into other tests.
        configure(None);
        assert!(configured_friend().is_none());
        assert!(active_friend().is_none());
    }

    #[test]
    fn recognizes_visit_failure_messages() {
        for line in [
            "This island doesn't allow everyone to guest!",
            "Couldn't warp you! Try again later. (SERVERS_DID_NOT_ACCEPT)",
            "You cannot visit this player's island right now!",
            "That player is not on their island!",
            "This island is currently unavailable!",
            "Couldn't find a player with that name!",
            "The island you're trying to visit is full.",
        ] {
            assert!(is_visit_failure_message(line), "expected failure: {line}");
        }
        for line in [
            "You are playing on profile: Apple",
            "BIN Auction started for Hyperion!",
            "Welcome to Hypixel SkyBlock!",
            "Your island is now open to visitors!",
            "Bob: This island is full!",
            "You have permission to visit this island!",
        ] {
            assert!(!is_visit_failure_message(line), "false positive: {line}");
        }
    }
}

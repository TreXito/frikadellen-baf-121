//! Spacing between logins, kept across restarts.
//!
//! A player whose connection drops reconnects after a few seconds and waits
//! longer each time it keeps failing. The bot reconnected every 5 s however
//! often it failed, and every process restart (config stall, island guard,
//! heartbeat, auth retry, account switch) logged in again at once, so a crash
//! loop became one login every few seconds for as long as it lasted: a login
//! rhythm no player makes, and the kind Hypixel answers with throttling.
//!
//! Every login attempt is written to `login_history.json` next to the
//! executable, so the spacing survives a restart. Before a login the bot
//! waits until both hold:
//! - the previous attempt is at least [`backoff_gap`] old, doubling with each
//!   attempt in a row that did not reach a stable session;
//! - fewer than [`MAX_PER_WINDOW`] attempts fall in the last [`WINDOW`].
//!
//! A session that stays up for [`STABLE_AFTER`] ends the streak.
//!
//! On top of that, a reconnect inside the same process (the connection dropped
//! or the server kicked the bot) waits a random [`RECONNECT_DELAY_SECS`]: a
//! player whose game dropped does not relog 5 s later every time. The first
//! login of a process (a fresh start, or the end of a planned rest break,
//! which restarts the process) does not get this extra wait.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The gap after a stable session dropped; doubles per failed attempt.
pub const BASE_GAP: Duration = Duration::from_secs(5);
/// The longest gap backoff asks for.
pub const MAX_GAP: Duration = Duration::from_secs(300);
/// A session up this long counts as stable.
pub const STABLE_AFTER: Duration = Duration::from_secs(300);
/// The rolling window the attempt cap applies to.
pub const WINDOW: Duration = Duration::from_secs(600);
/// At most this many attempts in any [`WINDOW`].
pub const MAX_PER_WINDOW: usize = 6;
/// Random wait before an in-process reconnect after a disconnect, in seconds.
pub const RECONNECT_DELAY_SECS: (u64, u64) = (10, 40);

/// Set once this process has made a login attempt: every later attempt is a
/// reconnect after a disconnect.
static ATTEMPTED_THIS_PROCESS: AtomicBool = AtomicBool::new(false);

/// The wait before a login: the backoff/window wait, and for a reconnect inside
/// the same process at least `reconnect_delay` as well. The longer one wins, so
/// a crash loop keeps its growing backoff.
pub fn login_wait(paced: Duration, reconnect: bool, reconnect_delay: Duration) -> Duration {
    if reconnect {
        paced.max(reconnect_delay)
    } else {
        paced
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LoginHistory {
    /// Unix seconds of recent login attempts, oldest first.
    #[serde(default)]
    pub attempts: Vec<u64>,
    /// Attempts in a row that have not reached a stable session.
    #[serde(default)]
    pub unstable_streak: u32,
}

/// The gap a player would leave after `streak` failed attempts in a row.
pub fn backoff_gap(streak: u32) -> Duration {
    let factor = 1u64 << streak.min(16);
    BASE_GAP
        .saturating_mul(factor.min(u32::MAX as u64) as u32)
        .min(MAX_GAP)
}

impl LoginHistory {
    /// How long to wait at unix second `now` before the next login. `jitter`
    /// (0.0 to 1.0) stretches the backoff gap by up to a quarter, so the gaps
    /// are not exact multiples of 5 s.
    pub fn wait_before_login(&self, now: u64, jitter: f64) -> Duration {
        let Some(&last) = self.attempts.last() else {
            return Duration::ZERO;
        };
        let gap = backoff_gap(self.unstable_streak).mul_f64(1.0 + 0.25 * jitter.clamp(0.0, 1.0));
        let since_last = Duration::from_secs(now.saturating_sub(last));
        let mut wait = gap.saturating_sub(since_last);

        let window_start = now.saturating_sub(WINDOW.as_secs());
        let recent: Vec<u64> = self
            .attempts
            .iter()
            .copied()
            .filter(|&t| t > window_start)
            .collect();
        if recent.len() >= MAX_PER_WINDOW {
            // wait until the oldest attempt that keeps us at the cap ages out
            let oldest = recent[recent.len() - MAX_PER_WINDOW];
            let until = Duration::from_secs((oldest + WINDOW.as_secs()).saturating_sub(now));
            wait = wait.max(until);
        }
        wait
    }

    /// Note an attempt at unix second `now`. It counts as unstable until
    /// [`Self::mark_stable`].
    pub fn record_attempt(&mut self, now: u64) {
        let keep_after = now.saturating_sub(WINDOW.as_secs());
        self.attempts.retain(|&t| t > keep_after);
        self.attempts.push(now);
        self.unstable_streak = self.unstable_streak.saturating_add(1);
    }

    pub fn mark_stable(&mut self) {
        self.unstable_streak = 0;
    }
}

fn history_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("login_history.json")))
        .unwrap_or_else(|| PathBuf::from("login_history.json"))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn load() -> LoginHistory {
    std::fs::read_to_string(history_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save(history: &LoginHistory) {
    match serde_json::to_string(history) {
        Ok(json) => {
            if let Err(e) = crate::utils::write_atomic(&history_path(), json.as_bytes(), false) {
                tracing::warn!("[LoginPacing] Could not write login history: {e}");
            }
        }
        Err(e) => tracing::warn!("[LoginPacing] Could not encode login history: {e}"),
    }
}

/// How long to wait before logging in now. Called right after a disconnect
/// for a reconnect, so a reconnect waits 10-40 s from the disconnect.
pub fn wait_before_login() -> Duration {
    use rand::Rng;
    let paced = load().wait_before_login(unix_now(), rand::random::<f64>());
    let reconnect = ATTEMPTED_THIS_PROCESS.load(Ordering::Relaxed);
    let delay = Duration::from_secs(
        rand::rng().random_range(RECONNECT_DELAY_SECS.0..=RECONNECT_DELAY_SECS.1),
    );
    login_wait(paced, reconnect, delay)
}

/// Record that a login is starting now.
pub fn record_attempt() {
    ATTEMPTED_THIS_PROCESS.store(true, Ordering::Relaxed);
    let mut history = load();
    history.record_attempt(unix_now());
    save(&history);
}

/// Record that the current session reached [`STABLE_AFTER`].
pub fn mark_stable() {
    let mut history = load();
    if history.unstable_streak != 0 {
        history.mark_stable();
        save(&history);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_first_login_does_not_wait() {
        assert_eq!(
            LoginHistory::default().wait_before_login(1_000, 0.0),
            Duration::ZERO
        );
    }

    #[test]
    fn backoff_doubles_up_to_five_minutes() {
        assert_eq!(backoff_gap(0), Duration::from_secs(5));
        assert_eq!(backoff_gap(1), Duration::from_secs(10));
        assert_eq!(backoff_gap(3), Duration::from_secs(40));
        assert_eq!(backoff_gap(6), Duration::from_secs(300));
        assert_eq!(backoff_gap(40), Duration::from_secs(300));
    }

    #[test]
    fn an_instant_restart_waits_out_the_gap() {
        let mut history = LoginHistory::default();
        history.record_attempt(1_000);
        // the restarted process wants to log in 2 s later; streak 1 asks for 10 s
        assert_eq!(
            history.wait_before_login(1_002, 0.0),
            Duration::from_secs(8)
        );
    }

    #[test]
    fn a_stable_session_resets_the_streak() {
        let mut history = LoginHistory::default();
        for t in [1_000, 1_010, 1_030] {
            history.record_attempt(t);
        }
        history.mark_stable();
        assert_eq!(
            history.wait_before_login(1_031, 0.0),
            Duration::from_secs(4)
        );
    }

    #[test]
    fn the_window_caps_attempts() {
        let mut history = LoginHistory::default();
        for t in 0..MAX_PER_WINDOW as u64 {
            history.record_attempt(10_000 + t * 10);
            history.mark_stable();
        }
        // six attempts in the last minute: wait until the first is 10 min old
        let now = 10_000 + 60;
        assert_eq!(
            history.wait_before_login(now, 0.0),
            Duration::from_secs(10_000 + WINDOW.as_secs() - now)
        );
    }

    #[test]
    fn jitter_only_stretches_the_gap() {
        let mut history = LoginHistory::default();
        history.record_attempt(1_000);
        let wait = history.wait_before_login(1_000, 1.0);
        assert_eq!(wait, Duration::from_millis(12_500));
    }

    #[test]
    fn only_a_reconnect_gets_the_extra_wait() {
        let delay = Duration::from_secs(95);
        // First login of a process (fresh start or rest-break end): as paced.
        assert_eq!(login_wait(Duration::ZERO, false, delay), Duration::ZERO);
        assert_eq!(
            login_wait(Duration::from_secs(10), false, delay),
            Duration::from_secs(10)
        );
        // Reconnect after a disconnect: at least the random delay...
        assert_eq!(login_wait(Duration::from_secs(5), true, delay), delay);
        // ...and a longer backoff of repeated failures still wins.
        assert_eq!(
            login_wait(Duration::from_secs(300), true, delay),
            Duration::from_secs(300)
        );
        assert!(RECONNECT_DELAY_SECS.0 == 10 && RECONNECT_DELAY_SECS.1 == 40);
    }

    #[test]
    fn old_attempts_are_dropped() {
        let mut history = LoginHistory::default();
        history.record_attempt(1_000);
        history.record_attempt(1_000 + WINDOW.as_secs() + 1);
        assert_eq!(history.attempts, vec![1_000 + WINDOW.as_secs() + 1]);
    }
}

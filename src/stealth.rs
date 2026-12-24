//! Stealth session pacing: the join/leave history an admin can actually pull.
//!
//! Everything a macro reviewer can see about an account without any behavioural
//! data is timing: when it logged in, when it logged out, and how much of the
//! day it was online. An account that never leaves, or that naps for the same
//! few minutes on the same schedule all day, is a machine on that evidence
//! alone — no movement, chat or buying behaviour has to be flagged for it to
//! look wrong.
//!
//! This module owns the two numbers that shape that history:
//!
//! * **the online span** — how long one connection lasts, drawn from a
//!   configured range with a triangular distribution so mid-length sessions
//!   cluster the way a person's sessions do, instead of every draw landing
//!   somewhere in a flat, uniform cloud (or worse, on the same endpoint);
//! * **the daily budget** — how much online time one "day" gets, redrawn ±9%
//!   each day. Once it is spent the bot does not take
//!   another short nap, it logs off for the night;
//! * **the night** — anchored to the wall clock, not to the hours played. Each
//!   account sleeps in its own window (a start between 02:00 and 04:00 UTC
//!   derived from the name, ±45 min each day, 7–9 h long), so the first
//!   login of every day lands at about the same clock time and a day lasts
//!   24 h on average. The old "24 h minus online time" night ignored the short
//!   breaks, so days ran 27–29 h and the login drifted 3–5 h later every day.
//!
//! It also holds the small timing helpers the rest of the bot uses to stop
//! acting on a metronome: short in-session pauses, jittered timer intervals, a
//! log-normal rest between commands and the bazaar resume after Coflnet's AH
//! countdown.
//!
//! Both numbers are persisted next to `rest_break.json`, so a crash or a manual
//! restart in the middle of a day does not hand the account a fresh budget and
//! a break cannot be laundered into extra play time.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rand::Rng;
use serde::{Deserialize, Serialize};

/// Triangular draw over `min..=max`: the average of two uniform draws.
///
/// A plain uniform draw spends as much time at the endpoints as anywhere else,
/// so a "60–300 min" range quietly turns into sessions that are frequently
/// either an hour or five hours long. The triangular shape clusters around the
/// middle: consecutive sessions still differ, but they read as one population
/// of similar-length sittings rather than two fixed extremes.
pub fn sample_range(min: u64, max: u64) -> u64 {
    if min >= max {
        return min;
    }
    let mut rng = rand::rng();
    let a = rng.random_range(min..=max);
    let b = rng.random_range(min..=max);
    (a + b) / 2
}

/// Daily online allowance drawn around the configured hint: `hint ±1/11` (660
/// minutes gives 10-12 h), so no two days carry the same budget. Hints below 15 minutes are floored, because
/// an allowance that small only produces machine-short days.
///
/// Returns 0 for a 0 hint, which is the "no daily cap" signal.
pub fn draw_budget_secs(hint_secs: u64) -> u64 {
    if hint_secs == 0 {
        return 0;
    }
    let lo = (hint_secs * 10 / 11).max(15 * 60);
    let hi = (hint_secs * 12 / 11).max(lo + 60);
    sample_range(lo, hi)
}

/// Length of the next online span: the drawn length, cut to what is left of
/// today's budget, but never below one minimum session. A last span shorter than
/// that is the 8 s login/logout loop `day_is_over` guards against: one session
/// of slight overrun before the night reads like a person, a 6 s login does not.
pub fn plan_online_secs(drawn_secs: u64, remaining_secs: u64, min_session_secs: u64) -> u64 {
    drawn_secs.min(remaining_secs.max(min_session_secs))
}

const DAY_SECS: u64 = 24 * 60 * 60;

// ── Wall-clock nights ────────────────────────────────────────────────────────

/// Earliest per-account night start, seconds after UTC midnight (02:00).
pub const NIGHT_BASE_EARLIEST_SECS: u64 = 2 * 60 * 60;
/// Width of the per-account night-start range (02:00–04:00 UTC).
pub const NIGHT_BASE_RANGE_SECS: u64 = 2 * 60 * 60;
/// Daily wobble around the account's night start.
pub const NIGHT_JITTER_SECS: u64 = 45 * 60;
/// Shortest night. 7–9 h: every 30 min of night is 30 min less online.
pub const NIGHT_MIN_SECS: u64 = 7 * 60 * 60;
/// Longest night.
pub const NIGHT_MAX_SECS: u64 = 9 * 60 * 60;
/// Shortest stretch [`plan_break`] plays on until the night: anything less
/// just starts the night.
pub const PLAY_ON_MIN_SECS: u64 = 60;
/// Shortest span a login inside (or right before) the night window gets: a
/// person who sits down late still stays a few minutes.
pub const LATE_SPAN_SECS: u64 = 10 * 60;

/// splitmix64 finaliser: a fixed, version-independent mixer, so the same
/// account gets the same windows on every build and every restart.
fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// FNV-1a over the lowercased name.
fn name_seed(ign: &str) -> u64 {
    let mut h: u64 = 0xCBF2_9CE4_8422_2325;
    for b in ign.trim().to_lowercase().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

/// Deterministic uniform value in `[0, 1)` for (`seed`, `salt`).
fn unit(seed: u64, salt: u64) -> f64 {
    (mix64(seed ^ mix64(salt)) >> 11) as f64 / (1u64 << 53) as f64
}

/// Deterministic triangular value in `[0, 1)`: the mean of two units.
fn tri_unit(seed: u64, salt: u64) -> f64 {
    (unit(seed, salt) + unit(seed, salt ^ 0x5555_5555_5555_5555)) / 2.0
}

/// The account's usual night start, seconds after UTC midnight, somewhere in
/// 02:00–04:00 UTC. Stable per name, so it needs no config field and no file.
pub fn night_base_secs(ign: &str) -> u64 {
    NIGHT_BASE_EARLIEST_SECS + mix64(name_seed(ign)) % NIGHT_BASE_RANGE_SECS
}

/// One night: offline from `start_unix` until `end_unix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Night {
    pub start_unix: u64,
    pub end_unix: u64,
}

impl Night {
    pub fn contains(&self, now_unix: u64) -> bool {
        self.start_unix <= now_unix && now_unix < self.end_unix
    }
}

/// The night that starts on UTC day `day` (days since the epoch): the
/// account's base start ±45 min, 7–9 h long, both drawn from the name and
/// the date so a restart never redraws them.
pub fn night_of_day(ign: &str, day: u64) -> Night {
    let seed = name_seed(ign);
    let jitter = (tri_unit(seed, day.wrapping_mul(4)) * (2 * NIGHT_JITTER_SECS + 1) as f64) as i64
        - NIGHT_JITTER_SECS as i64;
    let start = (day * DAY_SECS + night_base_secs(ign)) as i64 + jitter;
    let len = NIGHT_MIN_SECS
        + (tri_unit(seed, day.wrapping_mul(4) + 1) * (NIGHT_MAX_SECS - NIGHT_MIN_SECS + 1) as f64)
            as u64;
    let start = start.max(0) as u64;
    Night {
        start_unix: start,
        end_unix: start + len,
    }
}

/// The night in progress at `now_unix`, or the next one to come.
pub fn current_or_next_night(ign: &str, now_unix: u64) -> Night {
    let today = now_unix / DAY_SECS;
    for day in today.saturating_sub(1)..=today + 2 {
        let night = night_of_day(ign, day);
        if night.end_unix > now_unix {
            return night;
        }
    }
    // Unreachable: a night never ends more than a day after it starts.
    night_of_day(ign, today + 1)
}

/// True when UTC day `day` is this account's lighter day of its week. One
/// weekday per 7-day block, drawn from the name and the block.
pub fn is_light_day(ign: &str, day: u64) -> bool {
    let week = day / 7;
    mix64(name_seed(ign) ^ mix64(week.wrapping_add(0xD1B5))) % 7 == day % 7
}

/// The day's allowance: [`draw_budget_secs`]. `day` is the UTC date the day
/// starts on (kept for the light-day option, which is off).
pub fn draw_day_budget_secs(hint_secs: u64, ign: &str, day: u64) -> u64 {
    // The lighter weekly day is off: the allowance already varies from day to day.
    let _ = (ign, day);
    draw_budget_secs(hint_secs)
}

/// Upper end of the next short break, paced so what is left of today's budget
/// still fits before the night starts.
///
/// `slack` is the waking time left beyond the remaining budget; it is shared
/// out over the breaks still to come (about one per remaining session). The
/// result stays inside `min_break..=max_break`, so pacing only ever shortens
/// breaks and never invents a nap shorter than the configured minimum. With
/// the cap disabled (`remaining == u64::MAX`) nothing is paced.
pub fn paced_max_break_secs(
    min_break: u64,
    max_break: u64,
    until_night_secs: u64,
    remaining_budget_secs: u64,
    avg_session_secs: u64,
) -> u64 {
    let max_break = max_break.max(min_break);
    if remaining_budget_secs == u64::MAX {
        return max_break;
    }
    let slack = until_night_secs.saturating_sub(remaining_budget_secs);
    let breaks_left = remaining_budget_secs
        .div_ceil(avg_session_secs.max(60))
        .max(1);
    (slack / breaks_left).clamp(min_break, max_break)
}

/// Length of the next nap. Normally [`sample_range`] over `min_break..=max_nap`.
///
/// On a tight day [`paced_max_break_secs`] leaves (almost) no room above the
/// minimum, and nearly every nap lasted exactly the minimum (73% in a
/// simulation of the live settings). Such naps are drawn from ±30% around the
/// minimum instead (14–26 min for 20): the same offline time on average.
pub fn draw_nap_secs(min_break: u64, max_nap: u64) -> u64 {
    if max_nap <= min_break * 135 / 100 {
        sample_range(min_break * 7 / 10, min_break * 13 / 10)
    } else {
        sample_range(min_break, max_nap)
    }
}

/// End of the last night that is over at `now_unix`.
fn last_night_end(ign: &str, now_unix: u64) -> u64 {
    let today = now_unix / DAY_SECS;
    (today.saturating_sub(2)..=today)
        .map(|day| night_of_day(ign, day).end_unix)
        .filter(|&end| end <= now_unix)
        .max()
        .unwrap_or(0)
}

/// Length of the next online span: [`plan_online_secs`], then cut so it ends
/// when the night starts. A login inside the night window (or minutes before
/// it) still gets [`LATE_SPAN_SECS`].
pub fn plan_span_secs(
    drawn_secs: u64,
    remaining_secs: u64,
    min_session_secs: u64,
    now_unix: u64,
    night: Night,
) -> u64 {
    let planned = plan_online_secs(drawn_secs, remaining_secs, min_session_secs);
    let until_night = night.start_unix.saturating_sub(now_unix);
    planned.min(until_night.max(LATE_SPAN_SECS))
}

/// `HH:MM UTC` for log lines.
pub fn utc_hhmm(unix: u64) -> String {
    chrono::DateTime::from_timestamp(unix as i64, 0)
        .map(|d| d.format("%a %H:%M UTC").to_string())
        .unwrap_or_else(|| unix.to_string())
}

/// What the scheduler does once an online span is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakPlan {
    /// A nap of this many seconds; the day goes on.
    Short(u64),
    /// Off for the night: this many seconds, until the night window ends.
    Night(u64),
    /// Stay online this many more seconds (until the night window starts,
    /// or the budget runs out), then plan again.
    PlayOn(u64),
}

/// Decide between a nap, playing on, and the night.
///
/// The night starts when today's budget is gone, or once its window has
/// begun. When the nap plus one more minimum session would run into the
/// window, there is no nap: the session goes on until the window starts (or
/// the budget runs out, `remaining_secs`; `u64::MAX` = no cap), like a person
/// who plays until bedtime. It used to log off right there, a mean 20 min
/// (up to ~90) before the night. The night always ends when the window ends,
/// so the next day starts at the account's usual wake-up time and the day
/// length averages 24 h however the day went.
pub fn plan_break(
    now_unix: u64,
    night: Night,
    day_over: bool,
    short_secs: u64,
    min_session_secs: u64,
    min_break_secs: u64,
    remaining_secs: u64,
) -> BreakPlan {
    let into_night = now_unix
        .saturating_add(short_secs)
        .saturating_add(min_session_secs)
        > night.start_unix;
    let night_now = BreakPlan::Night(night.end_unix.saturating_sub(now_unix).max(min_break_secs));
    if day_over {
        return night_now;
    }
    if into_night {
        let play_on = night
            .start_unix
            .saturating_sub(now_unix)
            .min(remaining_secs);
        return if play_on >= PLAY_ON_MIN_SECS {
            BreakPlan::PlayOn(play_on)
        } else {
            night_now
        };
    }
    BreakPlan::Short(short_secs)
}

// ── In-session short pauses ──────────────────────────────────────────────────

/// Gap between two short pauses: 30–60 min.
pub const MICRO_PAUSE_GAP_SECS: (u64, u64) = (30 * 60, 60 * 60);
/// Length of a short pause: 1–3 min.
pub const MICRO_PAUSE_LEN_SECS: (u64, u64) = (60, 3 * 60);

/// Unix millis until which the current short pause runs (0 = none).
static MICRO_PAUSE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// Unix millis of the last AH flip Coflnet sent.
static LAST_AH_FLIP_MS: AtomicU64 = AtomicU64::new(0);

/// Wall-clock unix millis.
pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Draw the next short pause: (seconds until it starts, seconds it lasts).
pub fn next_micro_pause() -> (u64, u64) {
    let mut rng = rand::rng();
    (
        rng.random_range(MICRO_PAUSE_GAP_SECS.0..=MICRO_PAUSE_GAP_SECS.1),
        rng.random_range(MICRO_PAUSE_LEN_SECS.0..=MICRO_PAUSE_LEN_SECS.1),
    )
}

/// Start a short pause lasting `secs`.
pub fn begin_micro_pause(secs: u64) {
    MICRO_PAUSE_UNTIL_MS.store(now_unix_ms() + secs * 1000, Ordering::Relaxed);
}

/// True while a short pause runs: no bazaar, listing or claim GUI work. AH buys
/// are not affected.
pub fn micro_pause_active() -> bool {
    now_unix_ms() < MICRO_PAUSE_UNTIL_MS.load(Ordering::Relaxed)
}

/// Unix millis the bazaar last resumed after an AH countdown.
static BAZAAR_RESUMED_MS: AtomicU64 = AtomicU64::new(0);

/// Note that the bazaar just resumed after an AH countdown.
pub fn note_bazaar_resumed() {
    BAZAAR_RESUMED_MS.store(now_unix_ms(), Ordering::Relaxed);
}

/// Milliseconds since the bazaar last resumed (`u64::MAX` = never).
pub fn ms_since_bazaar_resume() -> u64 {
    match BAZAAR_RESUMED_MS.load(Ordering::Relaxed) {
        0 => u64::MAX,
        t => now_unix_ms().saturating_sub(t),
    }
}

/// Note that Coflnet just sent an AH flip (drives the bazaar resume).
pub fn note_ah_flip() {
    LAST_AH_FLIP_MS.store(now_unix_ms(), Ordering::Relaxed);
}

/// Unix millis of the last AH flip, 0 = none yet.
pub fn last_ah_flip_ms() -> u64 {
    LAST_AH_FLIP_MS.load(Ordering::Relaxed)
}

/// Unix millis of Coflnet's last AH countdown, 0 = none yet.
static LAST_AH_COUNTDOWN_MS: AtomicU64 = AtomicU64::new(0);

/// Note Coflnet's AH countdown ("flips in ~10 s"), whether or not bazaar
/// flipping is on (the bazaar pause only exists when it is).
pub fn note_ah_countdown() {
    LAST_AH_COUNTDOWN_MS.store(now_unix_ms(), Ordering::Relaxed);
}

/// A listing or claim (several seconds of GUI a buy can't interrupt) waits
/// this long after an AH flip: flips come in clusters, and a flip that waits
/// behind a listing is lost.
pub const GUI_QUIET_AFTER_FLIP_MS: u64 = 5_000;
/// ... and this long after Coflnet's countdown: the burst it announces lands
/// ~10 s later and lasts a few seconds.
pub const GUI_QUIET_AFTER_COUNTDOWN_MS: u64 = 20_000;

/// Whether an AH flip is likely within the next few seconds: one came in
/// the last [`GUI_QUIET_AFTER_FLIP_MS`], or a countdown in the last
/// [`GUI_QUIET_AFTER_COUNTDOWN_MS`]. `0` = never.
pub fn ah_flip_likely(now_ms: u64, last_flip_ms: u64, last_countdown_ms: u64) -> bool {
    let recent = |at: u64, window: u64| at > 0 && now_ms.saturating_sub(at) < window;
    recent(last_flip_ms, GUI_QUIET_AFTER_FLIP_MS)
        || recent(last_countdown_ms, GUI_QUIET_AFTER_COUNTDOWN_MS)
}

/// [`ah_flip_likely`] now.
pub fn ah_flip_likely_now() -> bool {
    ah_flip_likely(
        now_unix_ms(),
        LAST_AH_FLIP_MS.load(Ordering::Relaxed),
        LAST_AH_COUNTDOWN_MS.load(Ordering::Relaxed),
    )
}

/// A listing takes 7.5-9.3 s of GUI and is never cut off: one that would start
/// this close to the next countdown would run into the flips it announces.
pub const LISTING_LEAD_BEFORE_COUNTDOWN_MS: u64 = 9_000;

/// Whether Coflnet's next countdown is due within
/// [`LISTING_LEAD_BEFORE_COUNTDOWN_MS`]. It comes once a minute; after 5
/// minutes without one nothing is predicted. `0` = never.
pub fn countdown_due(now_ms: u64, last_countdown_ms: u64) -> bool {
    let age = now_ms.saturating_sub(last_countdown_ms);
    last_countdown_ms > 0
        && age < 5 * 60_000
        && age % 60_000 >= 60_000 - LISTING_LEAD_BEFORE_COUNTDOWN_MS
}

/// [`countdown_due`] now.
pub fn countdown_due_now() -> bool {
    countdown_due(now_unix_ms(), LAST_AH_COUNTDOWN_MS.load(Ordering::Relaxed))
}

// ── Jitter helpers ───────────────────────────────────────────────────────────

/// Standard normal draw (Box–Muller).
fn standard_normal() -> f64 {
    let mut rng = rand::rng();
    let u1: f64 = 1.0 - rng.random::<f64>(); // (0, 1]
    let u2: f64 = rng.random::<f64>();
    (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
}

/// Log-normal draw with the given median, clamped to `floor..=cap`.
pub fn lognormal_clamped(median: f64, sigma: f64, floor: f64, cap: f64) -> f64 {
    (median * (sigma * standard_normal()).exp()).clamp(floor, cap.max(floor))
}

/// Rest between two queued commands: log-normal around the configured
/// `command_delay_ms` (σ 0.35), never below 0.6× or above 3× of it.
pub fn command_rest_ms(configured_ms: u64) -> u64 {
    if configured_ms == 0 {
        return 0;
    }
    let base = configured_ms as f64;
    lognormal_clamped(base, 0.35, base * 0.6, base * 3.0).round() as u64
}

/// A rest of at least `floor_ms`: the floor plus a log-normal extra (median
/// a quarter of the floor, at most twice the floor), for delays that must not
/// get shorter than configured.
pub fn rest_at_least_ms(floor_ms: u64) -> u64 {
    if floor_ms == 0 {
        return 0;
    }
    let floor = floor_ms as f64;
    floor_ms + lognormal_clamped(floor * 0.25, 0.6, 0.0, floor * 2.0).round() as u64
}

/// A timer interval multiplied by a random 0.7–1.5, so periodic work does not
/// tick on a fixed clock.
pub fn jittered_secs(base_secs: u64) -> u64 {
    let factor = rand::rng().random_range(0.7..=1.5);
    ((base_secs as f64 * factor).round() as u64).max(1)
}

/// How long the bazaar stays paused after Coflnet's AH countdown: 18–24 s (it was a fixed 20 s).
pub fn draw_countdown_pause_ms() -> u64 {
    rand::rng().random_range(18_000..=24_000)
}

/// Quiet time after the last AH flip of a burst before bazaar work resumes:
/// log-normal, 3–20 s.
pub fn draw_post_flip_quiet_ms() -> u64 {
    lognormal_clamped(7_000.0, 0.5, 3_000.0, 20_000.0) as u64
}

/// Extra wait before a Manage Orders visit queued right after the bazaar
/// resumes: 5–40 s, so the visit is not phase-locked to the countdown.
pub fn draw_order_visit_delay_secs() -> u64 {
    rand::rng().random_range(5..=40)
}

/// When the bazaar may resume: the countdown pause deadline, or `quiet_ms`
/// after the last AH flip that came in during this pause, whichever is later.
/// Flips older than `paused_at_ms` belong to an earlier burst and are ignored.
pub fn bazaar_resume_at_ms(
    countdown_deadline_ms: u64,
    paused_at_ms: u64,
    last_flip_ms: u64,
    quiet_ms: u64,
) -> u64 {
    if last_flip_ms >= paused_at_ms && last_flip_ms > 0 {
        countdown_deadline_ms.max(last_flip_ms.saturating_add(quiet_ms))
    } else {
        countdown_deadline_ms
    }
}

/// Path of the stealth day state, kept next to the executable alongside
/// `session_times.json` / `profit_stats.json` / `rest_break.json`.
fn day_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("stealth_day.json")))
        .unwrap_or_else(|| PathBuf::from("stealth_day.json"))
}

/// One account's day: when it starts, how much online time it has used and
/// what it is allowed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StealthDay {
    /// Account this day belongs to. A file naming a different account starts a
    /// fresh day for the incoming one.
    pub ign: String,
    /// UNIX time the day starts counting from (set past the closing night when
    /// a day rolls over, so the offline gap itself never counts as play).
    pub anchor_unix: u64,
    /// Online seconds used out of `budget_secs`.
    pub spent_secs: u64,
    /// Allowed online seconds for this day, 0 = no cap.
    pub budget_secs: u64,
    /// UNIX time the current online span ends, 0 = none. A restart in the
    /// middle of a span goes on with it instead of drawing a new one.
    #[serde(default)]
    pub span_end_unix: u64,
}

/// Persistence + policy for the daily budget of a single account.
pub struct StealthTracker {
    day: StealthDay,
    path: PathBuf,
    /// Configured daily hint in seconds, 0 = cap disabled. Kept so a rollover
    /// can redraw the next day's budget without re-reading the config.
    daily_hint_secs: u64,
}

impl StealthTracker {
    /// Load the persisted day for `ign`, starting a fresh one when the file is
    /// missing or corrupt, names another account, or is older than a sane day
    /// window, or began before a night that is over by now (a box that was off
    /// overnight must not resume yesterday's spend).
    pub fn load(ign: &str, now_unix: u64, daily_hint_secs: u64) -> Self {
        Self::load_from(day_path(), ign, now_unix, daily_hint_secs)
    }

    fn load_from(path: PathBuf, ign: &str, now_unix: u64, daily_hint_secs: u64) -> Self {
        /// Anything older than this is yesterday's file, not a day in progress.
        const DAY_MAX_AGE_SECS: u64 = 36 * 60 * 60;
        /// A day that began this shortly before the night's end is today's.
        const EARLY_START_SECS: u64 = 60 * 60;

        let existing = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<StealthDay>(&raw).ok())
            .filter(|day| {
                day.ign == ign
                    && now_unix.saturating_sub(day.anchor_unix) <= DAY_MAX_AGE_SECS
                    // Only the scheduler rolls the day over, when it starts the
                    // night. After a night spent off without it (bot stopped,
                    // long break from the panel), the spent budget would send
                    // the bot to bed until the NEXT night ends.
                    && last_night_end(ign, now_unix) <= day.anchor_unix + EARLY_START_SECS
            });

        let mut tracker = match existing {
            Some(day) => StealthTracker {
                day,
                path,
                daily_hint_secs,
            },
            None => StealthTracker {
                day: StealthDay {
                    ign: ign.to_string(),
                    anchor_unix: now_unix,
                    spent_secs: 0,
                    budget_secs: draw_day_budget_secs(daily_hint_secs, ign, now_unix / DAY_SECS),
                    span_end_unix: 0,
                },
                path,
                daily_hint_secs,
            },
        };
        tracker.apply_hint();
        tracker
    }

    /// Keep the persisted allowance in step with the config: turning the cap on
    /// mid-day gives today an allowance, turning it off removes it. A day that
    /// already has one keeps it — redrawing on every restart would hand the
    /// account a fresh budget after every single break.
    fn apply_hint(&mut self) {
        if self.daily_hint_secs == 0 {
            self.day.budget_secs = 0;
        } else if self.day.budget_secs == 0 {
            self.day.budget_secs = self.draw_budget();
        }
    }

    /// Spend `secs` of online time against the day. Called from the 60s uptime
    /// tick with the delta counted while the connection was up, so time spent
    /// offline (a break, a crash gap) never eats into the budget.
    pub fn add_spent(&mut self, secs: u64) {
        if secs == 0 {
            return;
        }
        self.day.spent_secs = self.day.spent_secs.saturating_add(secs);
        self.save();
    }

    pub fn spent_secs(&self) -> u64 {
        self.day.spent_secs
    }

    pub fn budget_secs(&self) -> u64 {
        self.day.budget_secs
    }

    /// True when today's allowance is used up, i.e. the next break should end
    /// the day instead of being another nap.
    pub fn exceeded(&self) -> bool {
        self.day.budget_secs > 0 && self.day.spent_secs >= self.day.budget_secs
    }

    /// Online seconds left today; `u64::MAX` when the daily cap is disabled.
    pub fn remaining_secs(&self) -> u64 {
        if self.day.budget_secs == 0 {
            u64::MAX
        } else {
            self.day.budget_secs.saturating_sub(self.day.spent_secs)
        }
    }

    /// True when the day should end with the night off now: the budget is spent,
    /// or what is left is shorter than one minimum session.
    ///
    /// Without the second half the day could never close. Online time is
    /// counted on a 60 s tick, so a span clamped to the last few seconds of the
    /// budget (say 8 s left) adds nothing, the budget is never reached, and the
    /// bot looped "online 0.1m / offline 70-125m" all night without trading.
    pub fn day_is_over(&self, min_session_secs: u64) -> bool {
        self.exceeded() || self.remaining_secs() < min_session_secs
    }

    /// Roll over to a new day that starts after `offline_secs` of being logged
    /// off, with a freshly drawn allowance (lighter on the account's light day).
    pub fn start_new_day(&mut self, now_unix: u64, offline_secs: u64) {
        self.day.anchor_unix = now_unix.saturating_add(offline_secs);
        self.day.spent_secs = 0;
        self.day.budget_secs = self.draw_budget();
        self.day.span_end_unix = 0;
        self.save();
    }

    /// Remember when the current online span ends, for [`Self::resume_span_secs`].
    pub fn set_span_end(&mut self, end_unix: u64) {
        self.day.span_end_unix = end_unix;
        self.save();
    }

    /// What is left of the span a restart interrupted, `None` when there is
    /// none. At least [`LATE_SPAN_SECS`] (no login for a few seconds) and at most
    /// `max_session_secs` (a file from a wrong clock can't make a span endless).
    pub fn resume_span_secs(&self, now_unix: u64, max_session_secs: u64) -> Option<u64> {
        (self.day.span_end_unix > now_unix).then(|| {
            (self.day.span_end_unix - now_unix)
                .min(max_session_secs)
                .max(LATE_SPAN_SECS)
        })
    }

    /// Allowance for the day starting at `anchor_unix`.
    fn draw_budget(&self) -> u64 {
        draw_day_budget_secs(
            self.daily_hint_secs,
            &self.day.ign,
            self.day.anchor_unix / DAY_SECS,
        )
    }

    /// Account this day belongs to.
    pub fn ign(&self) -> &str {
        &self.day.ign
    }

    /// True when a daily cap is configured (nights only apply then).
    pub fn cap_enabled(&self) -> bool {
        self.day.budget_secs > 0
    }

    fn save(&self) {
        let Ok(raw) = serde_json::to_string(&self.day) else {
            return;
        };
        if let Err(e) = crate::utils::write_atomic(&self.path, raw.as_bytes(), true) {
            tracing::warn!("[Stealth] Failed to persist day state: {}", e);
        }
    }
}

/// The day state shared between the uptime tick and the break scheduler.
pub type SharedTracker = Arc<Mutex<StealthTracker>>;

/// Wrap a tracker for sharing between tasks.
pub fn share(tracker: StealthTracker) -> SharedTracker {
    Arc::new(Mutex::new(tracker))
}

/// Lock the shared day state without panicking on a poisoned mutex: the value
/// inside is a few counters that every task derives the same way, so reading
/// through the poison is strictly better than killing the scheduler.
pub fn lock(tracker: &SharedTracker) -> MutexGuard<'_, StealthTracker> {
    tracker.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("stealth_day_{}_{}.json", tag, std::process::id()))
    }

    #[test]
    fn sample_range_stays_inside_the_configured_range() {
        for _ in 0..500 {
            let v = sample_range(60, 300);
            assert!((60..=300).contains(&v), "{v} is outside 60..=300");
        }
    }

    #[test]
    fn sample_range_of_an_empty_or_inverted_range_is_the_low_end() {
        assert_eq!(sample_range(120, 120), 120);
        assert_eq!(sample_range(300, 60), 300);
    }

    #[test]
    fn sample_range_clusters_around_the_middle() {
        // Triangular over 60..=300 puts ~56% of draws in the middle third
        // (140..=220) where a uniform draw would put 33%. A failure here means
        // the sampler degenerated into something flat or endpoint-heavy.
        let mut in_middle_third = 0usize;
        for _ in 0..2000 {
            let v = sample_range(60, 300);
            if (140..=220).contains(&v) {
                in_middle_third += 1;
            }
        }
        assert!(
            in_middle_third > 1000,
            "only {in_middle_third}/2000 draws landed in the middle third"
        );
    }

    #[test]
    fn budget_is_drawn_around_the_hint() {
        let hint = 600 * 60;
        for _ in 0..200 {
            let b = draw_budget_secs(hint);
            assert!((hint * 10 / 11..=hint * 12 / 11).contains(&b), "{b}");
        }
        assert_eq!(draw_budget_secs(0), 0);
    }

    #[test]
    fn a_budget_a_few_seconds_short_still_ends_the_day() {
        // Spent 34_920 of 34_928 s. The old check
        // (spent >= budget) never fired, so the bot logged in for 0.1m and
        // straight back out every 70-125 min for 8 hours.
        let path = temp_path("nearly-spent");
        let _ = std::fs::remove_file(&path);
        let mut day = StealthTracker::load_from(path.clone(), "Notch", 1_000_000, 600 * 60);
        let budget = day.budget_secs();
        day.add_spent(budget - 8);
        let min_session = 60 * 60;

        assert!(!day.exceeded(), "the old check alone misses it");
        assert_eq!(day.remaining_secs(), 8);
        assert!(day.day_is_over(min_session));
        // And the next span is a real session, not 8 s.
        assert_eq!(
            plan_online_secs(245 * 60, day.remaining_secs(), min_session),
            min_session
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn plenty_of_budget_left_is_not_the_end_of_the_day() {
        let path = temp_path("plenty-left");
        let _ = std::fs::remove_file(&path);
        let mut day = StealthTracker::load_from(path.clone(), "Notch", 1_000_000, 600 * 60);
        day.add_spent(60);
        assert!(!day.day_is_over(60 * 60));
        // A drawn span longer than what is left is cut to the remainder...
        let remaining = day.remaining_secs();
        assert_eq!(
            plan_online_secs(remaining + 999, remaining, 60 * 60),
            remaining
        );
        // ...and a short draw is kept as drawn.
        assert_eq!(plan_online_secs(70 * 60, remaining, 60 * 60), 70 * 60);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_disabled_cap_never_ends_the_day() {
        assert_eq!(plan_online_secs(200 * 60, u64::MAX, 60 * 60), 200 * 60);
    }

    #[test]
    fn a_restart_mid_day_does_not_hand_out_a_fresh_budget() {
        let path = temp_path("resume");
        let _ = std::fs::remove_file(&path);

        let mut day = StealthTracker::load_from(path.clone(), "Notch", 1_000_000, 600 * 60);
        assert!(!day.exceeded());
        assert!(day.budget_secs() > 0);
        let budget = day.budget_secs();
        day.add_spent(budget);
        assert!(day.exceeded());

        // Same account, five minutes later: the spent budget survives.
        let resumed = StealthTracker::load_from(path.clone(), "Notch", 1_000_030, 600 * 60);
        assert!(resumed.exceeded());
        assert_eq!(resumed.spent_secs(), budget);

        // A different account starts its own day.
        let other = StealthTracker::load_from(path.clone(), "Jeb", 1_000_030, 600 * 60);
        assert_eq!(other.spent_secs(), 0);
        assert!(!other.exceeded());

        // Rolling the day resets the spend and moves the anchor past the night.
        let mut day = resumed;
        day.start_new_day(1_000_030, 9 * 3600);
        assert_eq!(day.spent_secs(), 0);
        assert!(!day.exceeded());
        assert!(day.budget_secs() > 0);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_day_older_than_the_window_starts_over() {
        let path = temp_path("stale");
        let _ = std::fs::remove_file(&path);

        let mut day = StealthTracker::load_from(path.clone(), "Notch", 1_000_000, 600 * 60);
        let budget = day.budget_secs();
        day.add_spent(budget);
        assert!(day.exceeded());

        // 40h later the file is yesterday's business, not a day in progress.
        let later =
            StealthTracker::load_from(path.clone(), "Notch", 1_000_000 + 40 * 3600, 600 * 60);
        assert!(!later.exceeded());
        assert_eq!(later.spent_secs(), 0);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_night_spent_off_starts_a_new_day() {
        let hint = 900 * 60;
        let night = night_of_day("Notch", 20_441);
        let load =
            |path: &PathBuf, now: u64| StealthTracker::load_from(path.clone(), "Notch", now, hint);

        // Played since the last night ended, stopped 1 h before this one with
        // the budget nearly gone, started again 10 min after the night.
        let path = temp_path("skipped-night");
        let _ = std::fs::remove_file(&path);
        let mut day = load(&path, night_of_day("Notch", 20_440).end_unix);
        day.add_spent(day.budget_secs() - 600);
        assert!(load(&path, night.start_unix - 3600).spent_secs() > 0);
        // During the night it is still the old day.
        assert!(load(&path, night.start_unix + 3600).spent_secs() > 0);
        assert_eq!(load(&path, night.end_unix + 600).spent_secs(), 0);

        // The normal wake-up: the day begins when the night ends.
        day.start_new_day(night.start_unix, night.end_unix - night.start_unix);
        day.add_spent(300);
        assert_eq!(load(&path, night.end_unix + 600).spent_secs(), 300);
        assert_eq!(load(&path, night.end_unix + 12 * 3600).spent_secs(), 300);

        // A new day begun in the last hour of the night is kept.
        let _ = std::fs::remove_file(&path);
        load(&path, night.end_unix - 1800).add_spent(300);
        assert_eq!(load(&path, night.end_unix + 600).spent_secs(), 300);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_restart_goes_on_with_the_same_span() {
        let path = temp_path("span");
        let _ = std::fs::remove_file(&path);
        let max = 300 * 60;
        let now = 1_000_000;
        let mut day = StealthTracker::load_from(path.clone(), "Notch", now, 600 * 60);
        assert_eq!(day.resume_span_secs(now, max), None);
        day.set_span_end(now + 7200);

        let mut resumed = StealthTracker::load_from(path.clone(), "Notch", now + 1200, 600 * 60);
        assert_eq!(resumed.resume_span_secs(now + 1200, max), Some(6000));
        // Nearly over: a short stay, not a login for a few seconds.
        assert_eq!(
            resumed.resume_span_secs(now + 7190, max),
            Some(LATE_SPAN_SECS)
        );
        // Over: draw a new one. Nonsense: capped.
        assert_eq!(resumed.resume_span_secs(now + 7200, max), None);
        resumed.set_span_end(now + 90 * 86_400);
        assert_eq!(resumed.resume_span_secs(now, max), Some(max));
        // The night ends it.
        resumed.start_new_day(now, 8 * 3600);
        assert_eq!(resumed.resume_span_secs(now, max), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tight_naps_vary_around_the_minimum() {
        let min = 20 * 60;
        let naps: Vec<u64> = (0..4000).map(|_| draw_nap_secs(min, min)).collect();
        assert!(naps.iter().all(|n| (14 * 60..=26 * 60).contains(n)));
        let mean = naps.iter().sum::<u64>() as f64 / naps.len() as f64;
        assert!((mean - min as f64).abs() < 20.0, "mean {mean}");
        let exact = naps.iter().filter(|n| **n / 60 == 20).count();
        assert!(exact < naps.len() / 4, "{exact} naps of 20 min");
        // With room above the minimum nothing changes.
        for _ in 0..500 {
            assert!((min..=3600).contains(&draw_nap_secs(min, 3600)));
        }
    }

    #[test]
    fn a_zero_hint_disables_the_daily_cap() {
        let path = temp_path("nocap");
        let _ = std::fs::remove_file(&path);

        let mut day = StealthTracker::load_from(path, "Notch", 1_000_000, 0);
        assert_eq!(day.budget_secs(), 0);
        day.add_spent(50 * 3600);
        assert!(!day.exceeded());
    }

    // ── Wall-clock nights ────────────────────────────────────────────────

    const NAMES: [&str; 5] = ["PlayerOne", "Notch", "Jeb_", "dinnerbone", "x"];

    #[test]
    fn night_windows_stay_inside_the_account_window() {
        for name in NAMES {
            let base = night_base_secs(name);
            assert!((2 * 3600..4 * 3600).contains(&base), "{name}: base {base}");
            for day in 20_000..20_400u64 {
                let night = night_of_day(name, day);
                let start_of_day = night.start_unix as i64 - (day * DAY_SECS) as i64;
                assert!(
                    (start_of_day - base as i64).abs() <= NIGHT_JITTER_SECS as i64,
                    "{name} day {day}: start {start_of_day} vs base {base}"
                );
                let len = night.end_unix - night.start_unix;
                assert!(
                    (NIGHT_MIN_SECS..=NIGHT_MAX_SECS).contains(&len),
                    "{name} day {day}: len {len}"
                );
                // Same inputs, same night: restarts never redraw it.
                assert_eq!(night, night_of_day(name, day));
                // Nights never overlap the next one.
                assert!(night.end_unix < night_of_day(name, day + 1).start_unix);
            }
        }
    }

    #[test]
    fn night_jitter_actually_varies() {
        let starts: std::collections::HashSet<u64> = (20_000..20_030u64)
            .map(|d| night_of_day("Notch", d).start_unix % DAY_SECS)
            .collect();
        assert!(starts.len() > 20, "only {} distinct starts", starts.len());
    }

    #[test]
    fn current_or_next_night_finds_the_right_one() {
        let day = 20_441u64;
        let night = night_of_day("Notch", day);
        // Before it: the upcoming night.
        assert_eq!(current_or_next_night("Notch", night.start_unix - 60), night);
        // Inside it: the same night.
        let mid = night.start_unix + 3600;
        assert!(night.contains(mid));
        assert_eq!(current_or_next_night("Notch", mid), night);
        // After it: tomorrow's.
        assert_eq!(
            current_or_next_night("Notch", night.end_unix),
            night_of_day("Notch", day + 1)
        );
    }

    #[test]
    fn one_light_day_per_week() {
        for name in NAMES {
            for week in 2_900..2_960u64 {
                let light = (week * 7..week * 7 + 7)
                    .filter(|&d| is_light_day(name, d))
                    .count();
                assert_eq!(light, 1, "{name} week {week}");
            }
        }
        let hint = 600 * 60;
        let day = (20_000..20_007u64)
            .find(|&d| is_light_day("Notch", d))
            .unwrap();
        for _ in 0..200 {
            let b = draw_day_budget_secs(hint, "Notch", day);
            assert!((hint * 10 / 11..=hint * 12 / 11).contains(&b), "{b}");
        }
        let normal = (20_000..20_007u64)
            .find(|&d| !is_light_day("Notch", d))
            .unwrap();
        for _ in 0..200 {
            let b = draw_day_budget_secs(hint, "Notch", normal);
            assert!((hint * 10 / 11..=hint * 12 / 11).contains(&b), "{b}");
        }
        assert_eq!(draw_day_budget_secs(0, "Notch", day), 0);
    }

    #[test]
    fn pacing_only_shortens_breaks() {
        let (lo, hi) = (30 * 60, 180 * 60);
        // Plenty of waking time: the configured range.
        assert_eq!(
            paced_max_break_secs(lo, hi, 15 * 3600, 3 * 3600, 3 * 3600),
            hi
        );
        // Tight: 12.5 h left, 10.9 h to play in ~4 sessions → ~24 min, floored to 30.
        assert_eq!(paced_max_break_secs(lo, hi, 45_000, 39_360, 3 * 3600), lo);
        // In between: slack 4 h over 2 sessions → 2 h.
        assert_eq!(
            paced_max_break_secs(lo, hi, 10 * 3600, 6 * 3600, 3 * 3600),
            2 * 3600
        );
        // No cap: untouched.
        assert_eq!(paced_max_break_secs(lo, hi, 3600, u64::MAX, 3 * 3600), hi);
    }

    #[test]
    fn spans_end_at_the_night() {
        let night = Night {
            start_unix: 100_000,
            end_unix: 130_000,
        };
        // Far from the night: as drawn.
        assert_eq!(plan_span_secs(7200, u64::MAX, 3600, 50_000, night), 7200);
        // Close: cut to the night start.
        assert_eq!(plan_span_secs(7200, u64::MAX, 3600, 97_000, night), 3000);
        // Inside the window or right before it: a short late span.
        assert_eq!(
            plan_span_secs(7200, u64::MAX, 3600, 99_900, night),
            LATE_SPAN_SECS
        );
        assert_eq!(
            plan_span_secs(7200, u64::MAX, 3600, 110_000, night),
            LATE_SPAN_SECS
        );
        // The budget still wins when it is the tighter limit.
        assert_eq!(plan_span_secs(7200, 4000, 3600, 50_000, night), 4000);
    }

    #[test]
    fn gui_work_waits_shortly_after_a_flip_or_a_countdown() {
        let now = 1_000_000;
        assert!(!ah_flip_likely(now, 0, 0));
        assert!(ah_flip_likely(now, now - 1_000, 0));
        assert!(!ah_flip_likely(now, now - GUI_QUIET_AFTER_FLIP_MS, 0));
        assert!(ah_flip_likely(now, 0, now - 15_000));
        assert!(!ah_flip_likely(
            now,
            now - 60_000,
            now - GUI_QUIET_AFTER_COUNTDOWN_MS
        ));
    }

    #[test]
    fn listings_do_not_start_right_before_the_countdown() {
        let at = 1_000_000;
        assert!(!countdown_due(at, 0));
        assert!(!countdown_due(at + 30_000, at));
        assert!(!countdown_due(at + 50_999, at));
        assert!(countdown_due(at + 51_000, at));
        assert!(countdown_due(at + 59_999, at));
        // One countdown was missed: the next minute still counts.
        assert!(!countdown_due(at + 90_000, at));
        assert!(countdown_due(at + 115_000, at));
        // No countdown for 5 minutes: nothing to wait for.
        assert!(!countdown_due(at + 355_000, at));
    }

    #[test]
    fn breaks_turn_into_the_night_at_the_window() {
        let night = Night {
            start_unix: 100_000,
            end_unix: 130_000,
        };
        let (min_session, min_break) = (3600, 1800);
        // A nap with a whole session after it, all before the night.
        assert_eq!(
            plan_break(50_000, night, false, 5400, min_session, min_break, u64::MAX),
            BreakPlan::Short(5400)
        );
        // The nap + one session would run into the night: no nap, play on
        // until the window starts (8000 s here)...
        assert_eq!(
            plan_break(92_000, night, false, 5400, min_session, min_break, u64::MAX),
            BreakPlan::PlayOn(8_000)
        );
        // ...or until the budget runs out, if that comes first.
        assert_eq!(
            plan_break(92_000, night, false, 5400, min_session, min_break, 3_000),
            BreakPlan::PlayOn(3_000)
        );
        // At the window (or less than a minute before it): the night.
        assert_eq!(
            plan_break(
                100_000,
                night,
                false,
                5400,
                min_session,
                min_break,
                u64::MAX
            ),
            BreakPlan::Night(30_000)
        );
        assert_eq!(
            plan_break(99_950, night, false, 5400, min_session, min_break, u64::MAX),
            BreakPlan::Night(30_050)
        );
        // Budget spent: night, until the window ends.
        assert_eq!(
            plan_break(60_000, night, true, 5400, min_session, min_break, 0),
            BreakPlan::Night(70_000)
        );
        // Never a night shorter than a nap.
        assert_eq!(
            plan_break(129_900, night, true, 5400, min_session, min_break, 0),
            BreakPlan::Night(min_break)
        );
    }

    /// Run the scheduler's span/break loop (same calls, same order as main.rs)
    /// over `days` simulated days and return each day's (wake-up unix, online
    /// seconds).
    fn simulate(name: &str, start_unix: u64, days: usize) -> Vec<(u64, u64)> {
        let path = temp_path(&format!("sim-{name}"));
        let _ = std::fs::remove_file(&path);
        let (min_s, max_s, min_b, max_b) = (60 * 60, 300 * 60, 30 * 60, 180 * 60);
        // 660 min, drawn to 10-12 h a day.
        let hint = 660 * 60;
        let mut now = start_unix;
        let mut day = StealthTracker::load_from(path.clone(), name, now, hint);
        let mut out = vec![];
        let mut wake = now;
        let mut online_today = 0;
        while out.len() < days {
            let night = current_or_next_night(name, now);
            let span = plan_span_secs(
                sample_range(min_s, max_s),
                day.remaining_secs(),
                min_s,
                now,
                night,
            );
            now += span;
            online_today += span;
            day.day.spent_secs += span;
            loop {
                let night = current_or_next_night(name, now);
                let hi = paced_max_break_secs(
                    min_b,
                    max_b,
                    night.start_unix.saturating_sub(now),
                    day.remaining_secs(),
                    (min_s + max_s) / 2,
                );
                let short = draw_nap_secs(min_b, hi);
                let remaining = day.remaining_secs();
                match plan_break(
                    now,
                    night,
                    day.day_is_over(min_s),
                    short,
                    min_s,
                    min_b,
                    remaining,
                ) {
                    BreakPlan::Short(secs) => now += secs,
                    BreakPlan::Night(secs) => {
                        out.push((wake, online_today));
                        day.start_new_day(now, secs);
                        now += secs;
                        wake = now;
                        online_today = 0;
                    }
                    BreakPlan::PlayOn(secs) => {
                        now += secs;
                        online_today += secs;
                        day.day.spent_secs += secs;
                        continue;
                    }
                }
                break;
            }
        }
        let _ = std::fs::remove_file(&path);
        out
    }

    #[test]
    fn simulated_days_last_24h_and_wake_at_the_same_clock_time() {
        for name in NAMES {
            // Start at 14:30 UTC, the end of a break.
            let days = simulate(name, 1_797_690_590, 22);
            // Skip the first (partial) day.
            let wakes: Vec<u64> = days[1..].iter().map(|d| d.0).collect();
            let base = night_base_secs(name);
            let earliest = base + NIGHT_MIN_SECS - NIGHT_JITTER_SECS;
            let latest = base + NIGHT_MAX_SECS + NIGHT_JITTER_SECS;
            for w in &wakes {
                let tod = w % DAY_SECS;
                assert!(
                    (earliest..=latest).contains(&tod),
                    "{name}: woke at {:.2}h, window {:.2}–{:.2}h",
                    tod as f64 / 3600.0,
                    earliest as f64 / 3600.0,
                    latest as f64 / 3600.0
                );
            }
            for pair in wakes.windows(2) {
                let len = pair[1] - pair[0];
                assert!(
                    (20 * 3600..=28 * 3600).contains(&len),
                    "{name}: a {:.1}h day",
                    len as f64 / 3600.0
                );
            }
            let avg = (wakes[wakes.len() - 1] - wakes[0]) as f64 / (wakes.len() - 1) as f64;
            assert!(
                (avg - DAY_SECS as f64).abs() < 30.0 * 60.0,
                "{name}: average day {:.2}h",
                avg / 3600.0
            );
            // The budget is still spent in the waking part of the day.
            let online: Vec<u64> = days[1..].iter().map(|d| d.1).collect();
            let mean = online.iter().sum::<u64>() as f64 / online.len() as f64 / 3600.0;
            assert!(
                (7.0..=12.5).contains(&mean),
                "{name}: {mean:.1}h online/day"
            );
            for o in &online {
                assert!(*o <= 13 * 3600, "{name}: {:.1}h online", *o as f64 / 3600.0);
            }
        }
    }

    // ── Short pauses and jitter ──────────────────────────────────────────

    #[test]
    fn micro_pauses_stay_in_bounds() {
        for _ in 0..1000 {
            let (gap, len) = next_micro_pause();
            assert!((30 * 60..=60 * 60).contains(&gap), "gap {gap}");
            assert!((60..=3 * 60).contains(&len), "len {len}");
        }
        // Total paused share stays a minority of online time.
        let (gaps, lens): (Vec<u64>, Vec<u64>) = (0..2000).map(|_| next_micro_pause()).unzip();
        let share = lens.iter().sum::<u64>() as f64
            / (gaps.iter().sum::<u64>() + lens.iter().sum::<u64>()) as f64;
        assert!((0.01..=0.1).contains(&share), "{share}");
    }

    #[test]
    fn a_micro_pause_switches_on_and_off() {
        MICRO_PAUSE_UNTIL_MS.store(0, Ordering::Relaxed);
        assert!(!micro_pause_active());
        begin_micro_pause(60);
        assert!(micro_pause_active());
        MICRO_PAUSE_UNTIL_MS.store(now_unix_ms() - 1, Ordering::Relaxed);
        assert!(!micro_pause_active());
    }

    #[test]
    fn jittered_intervals_stay_in_range() {
        let draws: Vec<u64> = (0..2000).map(|_| jittered_secs(60)).collect();
        assert!(draws.iter().all(|d| (42..=90).contains(d)), "{draws:?}");
        let distinct: std::collections::HashSet<_> = draws.iter().collect();
        assert!(distinct.len() > 30);
        assert!(jittered_secs(0) >= 1);
    }

    #[test]
    fn command_rest_is_lognormal_around_the_config() {
        let mut draws: Vec<u64> = (0..4000).map(|_| command_rest_ms(500)).collect();
        assert!(draws.iter().all(|d| (300..=1500).contains(d)));
        draws.sort_unstable();
        let median = draws[draws.len() / 2];
        assert!((440..=560).contains(&median), "median {median}");
        // Right-skewed: the slow tail is longer than the fast one.
        let p10 = draws[draws.len() / 10];
        let p90 = draws[draws.len() * 9 / 10];
        assert!(
            p90 - median > median - p10,
            "p10 {p10} p50 {median} p90 {p90}"
        );
        assert_eq!(command_rest_ms(0), 0);
    }

    #[test]
    fn a_floored_rest_never_goes_below_the_floor() {
        for _ in 0..2000 {
            let r = rest_at_least_ms(1500);
            assert!((1500..=4500).contains(&r), "{r}");
        }
        assert_eq!(rest_at_least_ms(0), 0);
    }

    #[test]
    fn bazaar_resume_waits_for_the_burst() {
        for _ in 0..500 {
            assert!((18_000..=24_000).contains(&draw_countdown_pause_ms()));
            assert!((3_000..=20_000).contains(&draw_post_flip_quiet_ms()));
            assert!((5..=40).contains(&draw_order_visit_delay_secs()));
        }
        let paused_at = 1_000_000;
        let deadline = paused_at + 40_000;
        // No flip in this burst: the countdown deadline.
        assert_eq!(bazaar_resume_at_ms(deadline, paused_at, 0, 5_000), deadline);
        // A flip from an earlier burst is ignored.
        assert_eq!(
            bazaar_resume_at_ms(deadline, paused_at, paused_at - 1, 5_000),
            deadline
        );
        // An early flip: still the deadline.
        assert_eq!(
            bazaar_resume_at_ms(deadline, paused_at, paused_at + 12_000, 5_000),
            deadline
        );
        // A late flip pushes the resume past it.
        assert_eq!(
            bazaar_resume_at_ms(deadline, paused_at, paused_at + 38_000, 15_000),
            paused_at + 53_000
        );
    }

    #[test]
    fn the_live_day_file_still_loads() {
        // stealth_day.json as written by an older build.
        let path = temp_path("live-format");
        std::fs::write(
            &path,
            r#"{"ign":"PlayerOne","anchor_unix":1797690590,"spent_secs":0,"budget_secs":39360}"#,
        )
        .unwrap();
        let day = StealthTracker::load_from(path.clone(), "PlayerOne", 1_797_690_600, 600 * 60);
        assert_eq!(day.budget_secs(), 39_360);
        assert_eq!(day.spent_secs(), 0);
        let _ = std::fs::remove_file(&path);
    }
}

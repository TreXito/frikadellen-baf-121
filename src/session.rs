//! Cross-restart session markers shared between the binary (`main.rs`) and the
//! web control panel (`web/server.rs`).
//!
//! A restart caused by an **account switch** must start a FRESH session for the
//! incoming account: profit and uptime both reset to 0. A crash, manual
//! relaunch, or humanization rest break must instead CARRY those totals across
//! the gap. The two cases cannot be told apart at startup from timing alone (a
//! rapid switch looks exactly like a quick restart within the 5-minute session
//! window), so the switch path drops a marker naming the incoming account and
//! the next startup consumes it.

use std::path::PathBuf;

/// Path to the account-switch marker, kept next to the executable alongside
/// `session_times.json` / `profit_stats.json` / `rest_break.json`.
pub fn account_switch_marker_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("account_switch.json")))
        .unwrap_or_else(|| PathBuf::from("account_switch.json"))
}

/// Record that the NEXT process start is an account switch to `ign`. Written by
/// the web panel's switch button and the automatic account-rotation timer right
/// before they restart the process.
pub fn write_account_switch_marker(ign: &str) {
    let v = serde_json::json!({ "ign": ign });
    if let Err(e) = std::fs::write(account_switch_marker_path(), v.to_string()) {
        tracing::warn!(
            "[AccountSwitch] Failed to write account-switch marker: {}",
            e
        );
    }
}

/// Consume the account-switch marker: returns `true` when a marker exists for
/// `ign`, deleting it so the reset happens exactly once. A marker naming a
/// different account is left in place (defensive — the switch always targets the
/// account that is about to start).
pub fn take_account_switch(ign: &str) -> bool {
    let path = account_switch_marker_path();
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return false;
    };
    let matches = serde_json::from_str::<serde_json::Value>(&contents)
        .ok()
        .and_then(|v| v.get("ign").and_then(|x| x.as_str()).map(|s| s == ign))
        .unwrap_or(false);
    if matches {
        let _ = std::fs::remove_file(&path);
    }
    matches
}

/// Active COFL license entries discovered from `/cofl licenses list` responses.
/// Keyed by lowercase IGN, value = (global license index, tier). `NONE` tiers are
/// kept so a known-unlicensed account can be distinguished from an unknown one.
pub type LicenseMap = std::collections::HashMap<String, (u32, String)>;

/// Return the active (non-NONE) license for `ign`, if known.
pub fn active_license_for<'a>(map: &'a LicenseMap, ign: &str) -> Option<&'a (u32, String)> {
    map.get(&ign.trim().to_lowercase())
        .filter(|(_, tier)| !tier.eq_ignore_ascii_case("NONE"))
}

/// Decide whether a COFL license needs to be transferred to `target`.
///
/// If the target already has an active license, leave it alone. Otherwise move
/// the current account's active license, if any. Returns `None` when no transfer
/// is needed (target already licensed, or current has no active license).
pub fn license_transfer_index(
    map: &LicenseMap,
    current_ign: &str,
    target_ign: &str,
) -> Option<u32> {
    if active_license_for(map, target_ign).is_some() {
        return None;
    }
    active_license_for(map, current_ign).map(|(idx, _)| *idx)
}

#[cfg(test)]
mod license_tests {
    use super::*;

    fn map(entries: &[(&str, u32, &str)]) -> LicenseMap {
        entries
            .iter()
            .map(|(ign, idx, tier)| (ign.to_lowercase(), (*idx, tier.to_string())))
            .collect()
    }

    #[test]
    fn transfer_when_target_has_none() {
        let m = map(&[("main", 1, "PREMIUM"), ("alt", 2, "NONE")]);
        assert_eq!(license_transfer_index(&m, "Main", "ALT"), Some(1));
    }

    #[test]
    fn keep_targets_own_license() {
        let m = map(&[("main", 1, "PREMIUM"), ("alt", 2, "STARTER_PREMIUM")]);
        assert_eq!(license_transfer_index(&m, "main", "alt"), None);
    }

    #[test]
    fn no_transfer_when_current_unlicensed() {
        let m = map(&[("main", 1, "NONE"), ("alt", 2, "NONE")]);
        assert_eq!(license_transfer_index(&m, "main", "alt"), None);
    }

    #[test]
    fn unknown_target_falls_back_to_current_active() {
        let m = map(&[("main", 1, "PREMIUM")]);
        assert_eq!(license_transfer_index(&m, "main", "newalt"), Some(1));
    }
}

use once_cell::sync::Lazy;
use parking_lot::RwLock;
use regex::Regex;
use serde_json::Value as JsonValue;
use std::sync::Arc;
use tracing::{debug, info};

use crate::types::{BotState, WindowType};

/// Compiled once and reused: stripping Minecraft color codes runs on every
/// chat line (and several times per line), so recompiling the regex per call
/// was pure waste.
static COLOR_CODE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"§[0-9a-fk-or]").unwrap());

/// Event handlers for bot events
pub struct BotEventHandlers {
    /// Current window title
    current_window_title: Arc<RwLock<Option<String>>>,
    /// Current window type
    current_window_type: Arc<RwLock<Option<WindowType>>>,
    /// Current window ID
    current_window_id: Arc<RwLock<Option<u8>>>,
    /// The SAME `Arc` as `BotClient`/`BotClientState`'s `last_window_id`, which is the
    /// value every `click_window_slot` stale-guard reads.  It lives here so that a
    /// window closing (ours via `send_raw_close`, or the server's `ContainerClose`)
    /// resets it in the one place window tracking is already cleared.
    ///
    /// Before this it was written ONLY by the OpenScreen handler, so it meant "last
    /// window ever opened", never "window currently open".  The guard could therefore
    /// not tell a destroyed container from a live one, and a click landed on a
    /// container the server had closed 239 ms earlier: Hypixel threw
    /// "An exception occurred in your connection", routed the bot to Limbo, and
    /// Watchdog issued a 30-day ban (#01E34397) for an impossible action.
    last_window_id: Arc<RwLock<u8>>,
    /// Bot state shown in the web "Game View" cache, shared with BotClient.
    bot_state: Arc<RwLock<BotState>>,
    /// Cached window JSON served by /api/game-view, shared with BotClient.
    cached_window_json: Arc<RwLock<Option<String>>>,
    /// Regex for Coflnet chat messages
    #[allow(dead_code)]
    cofl_chat_regex: Regex,
}

impl BotEventHandlers {
    /// Create new event handlers with a standalone window-id cell.
    pub fn new() -> Self {
        Self::with_shared_window_id(Arc::new(RwLock::new(0)))
    }

    /// Create event handlers that share `last_window_id` with the owning
    /// `BotClient`/`BotClientState`.  Always use this on the real bot: the click
    /// guards read that cell, so it must be the one this type clears on close.
    pub fn with_shared_window_id(last_window_id: Arc<RwLock<u8>>) -> Self {
        Self::with_shared_state(
            last_window_id,
            Arc::new(RwLock::new(BotState::GracePeriod)),
            Arc::new(RwLock::new(None)),
        )
    }

    /// Create event handlers that also share the bot state and web Game View
    /// cache with the owning BotClient/BotClientState, so any window close
    /// (including a raw close the server never echoes) immediately clears the
    /// cached window instead of leaving /api/game-view showing a dead GUI.
    pub fn with_shared_state(
        last_window_id: Arc<RwLock<u8>>,
        bot_state: Arc<RwLock<BotState>>,
        cached_window_json: Arc<RwLock<Option<String>>>,
    ) -> Self {
        Self {
            current_window_title: Arc::new(RwLock::new(None)),
            current_window_type: Arc::new(RwLock::new(None)),
            current_window_id: Arc::new(RwLock::new(None)),
            last_window_id,
            bot_state,
            cached_window_json,
            cofl_chat_regex: Regex::new(r"\[Chat\]").unwrap(),
        }
    }

    /// Handle window open event
    pub async fn handle_window_open(&self, window_id: u8, window_type: &str, title: &str) {
        info!(
            "[Window] Opened: id={} type={} title=\"{}\"",
            window_id, window_type, title
        );

        // Take all four tracking locks together, in the same order as
        // `clear_window_tracking` and `claim_window_close`, so a concurrent
        // close cannot clear half of a freshly opened window's state.
        let mut tracked_id = self.current_window_id.write();
        let mut tracked_title = self.current_window_title.write();
        let mut tracked_type = self.current_window_type.write();
        let mut last_id = self.last_window_id.write();
        *tracked_id = Some(window_id);
        *tracked_title = Some(title.to_string());
        *tracked_type = Some(Self::classify_window(title));
        *last_id = window_id;
    }

    /// Handle window close event
    pub async fn handle_window_close(&self) {
        if let Some(title) = self.current_window_title.read().as_ref() {
            info!("[Window] Closed: title=\"{}\"", title);
        }

        self.clear_window_tracking();
    }

    /// Clear tracked window state (ID, title, type) synchronously.
    ///
    /// Called immediately after `send_raw_close()` so the bot never sees a
    /// stale `current_window_id()` while waiting for the server's
    /// `ClientboundContainerClose` response (which Hypixel does not always
    /// send reliably).  The `ContainerClose` handler calls
    /// `handle_window_close()` which also calls this method, so a duplicate
    /// clear is harmless.
    pub fn clear_window_tracking(&self) {
        let mut tracked_id = self.current_window_id.write();
        let mut tracked_title = self.current_window_title.write();
        let mut tracked_type = self.current_window_type.write();
        let mut last_id = self.last_window_id.write();
        *tracked_id = None;
        *tracked_title = None;
        *tracked_type = None;
        // 0 = "no container open" (0 is the player's own inventory, which every
        // click guard treats as always-valid).  Resetting it here is what makes the
        // `click_window_slot` stale-guard able to refuse a click into a container
        // that has already been destroyed.
        *last_id = 0;
        // Write the closed snapshot under the same locks so a concurrent open
        // cannot have its fresh cache overwritten by this clear.
        self.write_closed_window_cache();
    }

    /// Replace the cached web Game View snapshot with a closed-window record.
    ///
    /// Hypixel does not reliably send ClientboundContainerClose after our raw
    /// close packet, so the ContainerClose handler's cache rebuild may never
    /// run. Without this the panel kept showing the last Manage Auctions GUI
    /// (and its old botState) long after the bot had closed it and gone Idle.
    fn write_closed_window_cache(&self) {
        let bot_state = format!("{:?}", *self.bot_state.read());
        let json = serde_json::json!({
            "open": false,
            "botState": bot_state,
            "windowId": null,
            "title": null,
            "slots": [],
        });
        if let Ok(s) = serde_json::to_string(&json) {
            *self.cached_window_json.write() = Some(s);
        }
    }

    /// Atomically claim the close of `window_id`.
    ///
    /// Returns `true` only for the caller that finds `window_id` still tracked
    /// as open. The same critical section clears all window tracking, so two
    /// callers racing to close the same window cannot both pass the guard and
    /// write a `ContainerClose`. On 2026-12-14 16:21:18.679/.680 the Slot-31
    /// non-purchasable handler and `SafeClose` both passed the old
    /// check-then-clear guard 0.5 ms apart and sent window 54's close twice, a
    /// packet a vanilla client never produces. A caller for any other id gets
    /// `false` and leaves the tracked window untouched.
    ///
    /// Lock order is id, title, type, last_window_id everywhere in this module.
    pub fn claim_window_close(&self, window_id: u8) -> bool {
        let mut tracked_id = self.current_window_id.write();
        let mut tracked_title = self.current_window_title.write();
        let mut tracked_type = self.current_window_type.write();
        let mut last_id = self.last_window_id.write();
        if *tracked_id != Some(window_id) {
            return false;
        }
        *tracked_id = None;
        *tracked_title = None;
        *tracked_type = None;
        *last_id = 0;
        self.write_closed_window_cache();
        true
    }

    /// Handle chat message
    pub async fn handle_chat_message(&self, message: &str) {
        // Check if it's a Coflnet message
        let is_cofl = self.is_cofl_chat_message(message);

        // Strip color codes for pattern matching
        let clean = Self::remove_color_codes(message);

        // Log important Hypixel system messages at info level so they appear
        // in the terminal and log files, making bot behaviour easier to follow.
        // Uses specific prefixes/patterns to avoid false positives on player chat.
        if clean.contains("[Bazaar]")
            || clean.starts_with("You don't have")
            || clean.contains("stashed away")
            || clean.starts_with("You cannot")
            || clean.starts_with("Cancelled!")
            || clean.starts_with("You collected")
            || clean.starts_with("BIN Auction started")
            || clean.starts_with("Claiming")
            || clean.starts_with("Your auction")
        {
            info!("[HypixelChat] {}", clean);
        } else if !is_cofl {
            debug!("[Chat] {}", message);
        }
    }

    /// Parse window title from JSON format
    ///
    /// Window titles come in JSON format like:
    /// {"text":"","extra":[{"text":"Bazaar"}]}
    /// {"translate":"container.chest"}
    pub fn parse_window_title(&self, title_json: &str) -> String {
        // Try to parse as JSON
        match serde_json::from_str::<JsonValue>(title_json) {
            Ok(json) => {
                // Build the title by concatenating the root "text" and all "extra" elements.
                // Hypixel may split a title like "BIN Auction View" across multiple
                // extra elements (e.g. [{"text":"BIN "},{"text":"Auction View"}]) or
                // prepend an empty root text with a single extra element.
                let mut result = String::new();

                // Root "text" field
                if let Some(text) = json.get("text").and_then(|v| v.as_str()) {
                    result.push_str(text);
                }

                // Concatenate all extra elements' text fields
                if let Some(extra_array) = json.get("extra").and_then(|v| v.as_array()) {
                    for element in extra_array {
                        if let Some(text) = element.get("text").and_then(|v| v.as_str()) {
                            result.push_str(text);
                        }
                    }
                }

                if !result.is_empty() {
                    return result;
                }

                // Try "translate" field
                if let Some(translate) = json.get("translate").and_then(|v| v.as_str()) {
                    return translate.to_string();
                }

                // Return raw JSON if we can't parse it
                title_json.to_string()
            }
            Err(_) => {
                // Not valid JSON, return as-is
                title_json.to_string()
            }
        }
    }

    /// Classify window type based on title
    fn classify_window(title: &str) -> WindowType {
        let title_lower = title.to_lowercase();

        if title_lower.contains("bazaar") && !title_lower.contains("order") {
            WindowType::BazaarSearch
        } else if title_lower.contains("buy order")
            || title_lower.contains("sell offer")
            || title_lower.contains("order options")
        {
            WindowType::BazaarOrderCreation
        } else if title_lower.contains("manage orders") {
            WindowType::ManageOrders
        } else if title_lower.contains("bin auction view") || title_lower.contains("auction view") {
            WindowType::BinAuctionView
        } else if title_lower.contains("confirm purchase") {
            WindowType::ConfirmPurchase
        } else if title_lower.contains("storage")
            || title_lower.contains("chest")
            || title_lower.contains("backpack")
        {
            WindowType::Storage
        } else {
            WindowType::Other(title.to_string())
        }
    }

    /// Check if a message is from Coflnet chat
    pub fn is_cofl_chat_message(&self, message: &str) -> bool {
        // Remove Minecraft color codes first
        let clean = Self::remove_color_codes(message);

        // Check if it starts with [Chat]
        clean.starts_with("[Chat]")
    }

    /// Remove Minecraft color codes from text
    pub fn remove_color_codes(text: &str) -> String {
        // Minecraft color codes: §[0-9a-fk-or]. Uses a process-wide compiled
        // regex (see COLOR_CODE_RE) so this hot-path call doesn't recompile.
        COLOR_CODE_RE.replace_all(text, "").to_string()
    }

    /// Get current window title
    pub fn current_window_title(&self) -> Option<String> {
        self.current_window_title.read().clone()
    }

    /// Get current window type
    pub fn current_window_type(&self) -> Option<WindowType> {
        self.current_window_type.read().clone()
    }

    /// Get current window ID
    pub fn current_window_id(&self) -> Option<u8> {
        *self.current_window_id.read()
    }

    /// Extract SkyBlock item ID from NBT data
    ///
    /// SkyBlock items have a custom NBT tag structure:
    /// ExtraAttributes.id = "SKYBLOCK_ITEM_ID"
    pub fn extract_skyblock_id(nbt: &JsonValue) -> Option<String> {
        nbt.get("ExtraAttributes")
            .and_then(|ea| ea.get("id"))
            .and_then(|id| id.as_str())
            .map(|s| s.to_string())
    }

    /// Extract display name from item NBT
    ///
    /// Priority:
    /// 1. NBT display name (display.Name) - Custom Hypixel name
    /// 2. Item name - Vanilla name
    pub fn extract_display_name(nbt: &JsonValue) -> Option<String> {
        // Try NBT display name first
        if let Some(display) = nbt.get("display") {
            if let Some(name) = display.get("Name") {
                if let Some(name_str) = name.as_str() {
                    // Name might be JSON formatted
                    return Some(Self::parse_display_name_json(name_str));
                }
            }
        }

        None
    }

    /// Parse display name from JSON or plain text
    ///
    /// Display names can be:
    /// - JSON: {"text":"","extra":[{"text":"Dedication I"}]}
    /// - Plain text with color codes: §9Dedication I
    fn parse_display_name_json(name: &str) -> String {
        // Try to parse as JSON
        if let Ok(json) = serde_json::from_str::<JsonValue>(name) {
            let mut result = String::new();

            // Concatenate text from main and extra fields
            if let Some(text) = json.get("text") {
                if let Some(text_str) = text.as_str() {
                    result.push_str(text_str);
                }
            }

            if let Some(extra) = json.get("extra") {
                if let Some(extra_array) = extra.as_array() {
                    for item in extra_array {
                        if let Some(text) = item.get("text") {
                            if let Some(text_str) = text.as_str() {
                                result.push_str(text_str);
                            }
                        } else if let Some(text_str) = item.as_str() {
                            result.push_str(text_str);
                        }
                    }
                }
            }

            Self::remove_color_codes(&result).trim().to_string()
        } else {
            // Plain text with color codes
            Self::remove_color_codes(name).trim().to_string()
        }
    }

    /// Find slot with specific item name in window
    pub async fn find_slot_with_name(
        &self,
        slots: &[Option<crate::types::ItemStack>],
        name: &str,
    ) -> Option<usize> {
        for (idx, slot) in slots.iter().enumerate() {
            if let Some(item) = slot {
                if item.name.contains(name) {
                    return Some(idx);
                }
            }
        }
        None
    }

    /// Parse price from item lore
    ///
    /// Looks for patterns like:
    /// "Price: 1,234,567 coins"
    /// "Cost: 1.2M coins"
    pub fn parse_price_from_lore(lore: &[String]) -> Option<f64> {
        let price_regex = Regex::new(r"(?:Price|Cost):\s*([0-9,\.]+)\s*([KMB])?\s*coins?").unwrap();

        for line in lore {
            let clean = Self::remove_color_codes(line);

            if let Some(captures) = price_regex.captures(&clean) {
                if let Some(number_str) = captures.get(1) {
                    // Remove commas
                    let number_clean = number_str.as_str().replace(",", "");

                    if let Ok(mut value) = number_clean.parse::<f64>() {
                        // Apply multiplier if present
                        if let Some(multiplier) = captures.get(2) {
                            value *= match multiplier.as_str() {
                                "K" => 1_000.0,
                                "M" => 1_000_000.0,
                                "B" => 1_000_000_000.0,
                                _ => 1.0,
                            };
                        }

                        return Some(value);
                    }
                }
            }
        }

        None
    }

    /// Parse bazaar price from sign text
    ///
    /// Sign shows current instant-buy/sell prices like:
    /// "Instant-Buy: 1,234.5"
    /// "Instant-Sell: 5,678.9"
    pub fn parse_bazaar_sign_price(sign_lines: &[String]) -> Option<f64> {
        let price_regex = Regex::new(r"Instant-(?:Buy|Sell):\s*([0-9,\.]+)").unwrap();

        for line in sign_lines {
            let clean = Self::remove_color_codes(line);

            if let Some(captures) = price_regex.captures(&clean) {
                if let Some(number_str) = captures.get(1) {
                    let number_clean = number_str.as_str().replace(",", "");

                    if let Ok(value) = number_clean.parse::<f64>() {
                        return Some(value);
                    }
                }
            }
        }

        None
    }
}

impl Default for BotEventHandlers {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_window_title_with_extra() {
        let handlers = BotEventHandlers::new();
        let json = r#"{"text":"","extra":[{"text":"Bazaar"}]}"#;
        let title = handlers.parse_window_title(json);
        assert_eq!(title, "Bazaar");
    }

    #[test]
    fn test_parse_window_title_translate() {
        let handlers = BotEventHandlers::new();
        let json = r#"{"translate":"container.chest"}"#;
        let title = handlers.parse_window_title(json);
        assert_eq!(title, "container.chest");
    }

    #[test]
    fn test_parse_window_title_multi_extra() {
        let handlers = BotEventHandlers::new();
        // Hypixel may split a title across multiple extra elements
        let json = r#"{"text":"","extra":[{"text":"BIN "},{"text":"Auction View"}]}"#;
        let title = handlers.parse_window_title(json);
        assert_eq!(title, "BIN Auction View");
    }

    #[test]
    fn test_parse_window_title_extra_with_empty_first() {
        let handlers = BotEventHandlers::new();
        // First extra element is empty, second has the title
        let json = r#"{"text":"","extra":[{"text":""},{"text":"Confirm Purchase"}]}"#;
        let title = handlers.parse_window_title(json);
        assert_eq!(title, "Confirm Purchase");
    }

    #[test]
    fn test_parse_window_title_root_text_with_extra() {
        let handlers = BotEventHandlers::new();
        // Root text and extra elements should be concatenated
        let json = r#"{"text":"Your ","extra":[{"text":"Bazaar Orders"}]}"#;
        let title = handlers.parse_window_title(json);
        assert_eq!(title, "Your Bazaar Orders");
    }

    #[test]
    fn test_parse_window_title_direct_text() {
        let handlers = BotEventHandlers::new();
        let json = r#"{"text":"BIN Auction View"}"#;
        let title = handlers.parse_window_title(json);
        assert_eq!(title, "BIN Auction View");
    }

    #[test]
    fn test_parse_window_title_plain_text() {
        let handlers = BotEventHandlers::new();
        // Non-JSON plain text should be returned as-is
        let title = handlers.parse_window_title("Auction View");
        assert_eq!(title, "Auction View");
    }

    #[test]
    fn test_remove_color_codes() {
        let text = "§aGreen§r §bBlue§r Normal";
        let clean = BotEventHandlers::remove_color_codes(text);
        assert_eq!(clean, "Green Blue Normal");
    }

    #[test]
    fn test_is_cofl_chat_message() {
        let handlers = BotEventHandlers::new();
        assert!(handlers.is_cofl_chat_message("§7[Chat] Test message"));
        assert!(handlers.is_cofl_chat_message("[Chat] Test message"));
        assert!(!handlers.is_cofl_chat_message("Regular message"));
    }

    #[test]
    fn test_classify_window() {
        assert!(matches!(
            BotEventHandlers::classify_window("Bazaar"),
            WindowType::BazaarSearch
        ));

        assert!(matches!(
            BotEventHandlers::classify_window("Create Buy Order"),
            WindowType::BazaarOrderCreation
        ));

        assert!(matches!(
            BotEventHandlers::classify_window("BIN Auction View"),
            WindowType::BinAuctionView
        ));

        assert!(matches!(
            BotEventHandlers::classify_window("Confirm Purchase"),
            WindowType::ConfirmPurchase
        ));
    }

    #[test]
    fn test_parse_display_name_json() {
        let json = r#"{"text":"","extra":[{"text":"Dedication I"}]}"#;
        let name = BotEventHandlers::parse_display_name_json(json);
        assert_eq!(name, "Dedication I");
    }

    #[test]
    fn test_parse_display_name_with_colors() {
        let text = "§9Dedication I";
        let name = BotEventHandlers::parse_display_name_json(text);
        assert_eq!(name, "Dedication I");
    }

    #[test]
    fn test_parse_price_from_lore() {
        let lore = vec![
            "".to_string(),
            "§7Price: §61,234,567 coins".to_string(),
            "".to_string(),
        ];

        let price = BotEventHandlers::parse_price_from_lore(&lore);
        assert_eq!(price, Some(1_234_567.0));
    }

    #[test]
    fn test_parse_price_with_multiplier() {
        let lore = vec!["§7Cost: §61.2M coins".to_string()];

        let price = BotEventHandlers::parse_price_from_lore(&lore);
        assert_eq!(price, Some(1_200_000.0));
    }

    /// Regression: ban #01E34397.  `last_window_id` is the cell every
    /// `click_window_slot` stale-guard compares against.  Closing a window MUST zero
    /// it, otherwise the guard reads "last window ever opened", waves the click
    /// through, and the bot clicks a container the server already destroyed.
    #[tokio::test]
    async fn closing_a_window_clears_the_id_the_click_guard_reads() {
        let last_window_id = Arc::new(RwLock::new(0u8));
        let handlers = BotEventHandlers::with_shared_window_id(last_window_id.clone());

        handlers
            .handle_window_open(25, "Generic9x4", "Co-op Auction House")
            .await;
        assert_eq!(
            *last_window_id.read(),
            25,
            "open must publish the window id"
        );

        // The server's ContainerClose path.
        handlers.handle_window_close().await;
        assert_eq!(
            *last_window_id.read(),
            0,
            "after close the guard must no longer believe window 25 is clickable"
        );

        // The `send_raw_close()` path closes without waiting for the server echo.
        handlers
            .handle_window_open(26, "Generic9x3", "Your Bids")
            .await;
        assert_eq!(*last_window_id.read(), 26);
        handlers.clear_window_tracking();
        assert_eq!(*last_window_id.read(), 0);
        assert_eq!(handlers.current_window_id(), None);
    }

    /// Regression: 2026-12-14 16:21:18.679/.680. The Slot-31 non-purchasable
    /// handler and SafeClose both checked `current_window_id()` and cleared
    /// tracking afterwards, so both passed the guard and two `ContainerClose`
    /// packets for window 54 went out 1.1 ms apart. `claim_window_close` makes
    /// the check and the clear one atomic step; only one caller may win.
    #[tokio::test]
    async fn claim_window_close_lets_only_one_concurrent_caller_win() {
        let last_window_id = Arc::new(RwLock::new(0u8));
        let handlers = Arc::new(BotEventHandlers::with_shared_window_id(
            last_window_id.clone(),
        ));
        handlers
            .handle_window_open(54, "Generic9x6", "BIN Auction View")
            .await;

        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let handlers = handlers.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                handlers.claim_window_close(54)
            }));
        }
        let winners = threads
            .into_iter()
            .map(|t| t.join().expect("claim thread panicked"))
            .filter(|won| *won)
            .count();

        assert_eq!(
            winners, 1,
            "exactly one caller may send the close for an open window"
        );
        assert_eq!(handlers.current_window_id(), None);
        assert_eq!(*last_window_id.read(), 0);
    }

    #[tokio::test]
    async fn claim_window_close_leaves_a_different_open_window_tracked() {
        let last_window_id = Arc::new(RwLock::new(0u8));
        let handlers = BotEventHandlers::with_shared_window_id(last_window_id.clone());
        handlers
            .handle_window_open(54, "Generic9x6", "BIN Auction View")
            .await;

        assert!(!handlers.claim_window_close(55));
        assert_eq!(handlers.current_window_id(), Some(54));
        assert_eq!(
            handlers.current_window_title().as_deref(),
            Some("BIN Auction View")
        );
        assert_eq!(*last_window_id.read(), 54);

        assert!(handlers.claim_window_close(54));
        assert!(!handlers.claim_window_close(54));
        assert_eq!(handlers.current_window_id(), None);
        assert_eq!(handlers.current_window_title(), None);
        assert!(handlers.current_window_type().is_none());
        assert_eq!(*last_window_id.read(), 0);
    }

    #[tokio::test]
    async fn clearing_window_tracking_clears_the_web_game_view_cache() {
        let last_window_id = Arc::new(RwLock::new(0u8));
        let bot_state = Arc::new(RwLock::new(BotState::ClaimingSold));
        let cached = Arc::new(RwLock::new(None));
        let handlers =
            BotEventHandlers::with_shared_state(last_window_id, bot_state.clone(), cached.clone());
        handlers
            .handle_window_open(61, "Generic9x5", "Manage Auctions")
            .await;
        *cached.write() = Some(
            serde_json::json!({
                "open": true,
                "botState": "ClaimingSold",
                "windowId": 61,
                "title": "Manage Auctions",
                "slotCount": 81,
                "slots": [{"slot": 10, "displayName": "Ancient Final Destination Chestplate"}],
            })
            .to_string(),
        );

        *bot_state.write() = BotState::Idle;
        handlers.clear_window_tracking();

        let parsed: serde_json::Value =
            serde_json::from_str(cached.read().as_deref().unwrap()).unwrap();
        assert_eq!(parsed["open"], false);
        assert_eq!(parsed["botState"], "Idle");
        assert_eq!(parsed["windowId"], serde_json::Value::Null);
        assert_eq!(parsed["title"], serde_json::Value::Null);
        assert_eq!(parsed["slots"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn claim_window_close_only_clears_cache_when_it_wins() {
        let last_window_id = Arc::new(RwLock::new(0u8));
        let bot_state = Arc::new(RwLock::new(BotState::ClaimingSold));
        let cached = Arc::new(RwLock::new(None));
        let handlers =
            BotEventHandlers::with_shared_state(last_window_id, bot_state.clone(), cached.clone());
        handlers
            .handle_window_open(61, "Generic9x5", "Manage Auctions")
            .await;
        let open_json = serde_json::json!({
            "open": true,
            "botState": "ClaimingSold",
            "windowId": 61,
            "title": "Manage Auctions",
            "slots": [],
        })
        .to_string();
        *cached.write() = Some(open_json.clone());

        // A close for a different window must leave both tracking and cache alone.
        assert!(!handlers.claim_window_close(62));
        assert_eq!(cached.read().as_deref(), Some(open_json.as_str()));

        *bot_state.write() = BotState::Idle;
        assert!(handlers.claim_window_close(61));
        let parsed: serde_json::Value =
            serde_json::from_str(cached.read().as_deref().unwrap()).unwrap();
        assert_eq!(parsed["open"], false);
        assert_eq!(parsed["botState"], "Idle");
    }
}

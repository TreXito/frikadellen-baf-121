//! Frikadellen BAF (Bazaar Auction Flipper) for Hypixel Skyblock
//!
//! A high-performance Minecraft bot for automated bazaar and auction house flipping.
//! Rust port of the original TypeScript implementation using the Azalea framework.

pub mod ah_claims;
pub mod ah_ledger;
pub mod ah_slot_swap;
pub mod auction_ownership;
pub mod backend;
pub mod bazaar_cleanup;
pub mod bazaar_defer;
pub mod bazaar_gates;
pub mod bazaar_ledger;
pub mod bazaar_market;
pub mod bazaar_picker;
pub mod bazaar_pricing;
pub mod bazaar_sell_hold;
pub mod bazaar_tracker;
pub mod bot;
pub mod challenge;
pub mod config;
pub mod gui;
pub mod handlers;
pub mod hypixel_ping;
pub mod hypixel_status;
pub mod inventory;
pub mod listing_guard;
pub mod logging;
pub mod login_pacing;
pub mod new_item_pricing;
pub mod profit;
pub mod session;
pub mod state;
pub mod stealth;
pub mod types;
pub mod updater;
pub mod utils;
pub mod visitfriend;
pub mod vps;
pub mod web;
pub mod webhook;
pub mod websocket;

pub use bot::{BotClient, BotEvent, BotEventHandlers};
pub use types::{BazaarFlipRecommendation, BotState, CommandPriority, CommandType, Flip};
pub use web::{start_web_server, WebSharedState};

//! Frikadellen BAF (Bazaar Auction Flipper) for Hypixel Skyblock
//!
//! A high-performance Minecraft bot for automated bazaar and auction house flipping.
//! Rust port of the original TypeScript implementation using the Azalea framework.

pub mod auction_ownership;
pub mod backend;
pub mod bazaar_tracker;
pub mod bot;
pub mod config;
pub mod gui;
pub mod handlers;
pub mod hypixel_ping;
pub mod hypixel_status;
pub mod inventory;
pub mod logging;
pub mod login_pacing;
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

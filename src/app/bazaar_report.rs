//! Reporting of bazaar ledger events (realised profit from Hypixel's claim and
//! instasell lines): session BZ profit, in-game chat and the webhook digest.

use frikadellen_baf::bazaar_ledger::{LedgerChatEvent, SaleReport};
use frikadellen_baf::logging::print_mc_chat;
use frikadellen_baf::profit::ProfitTracker;
use tokio::sync::broadcast;
use tracing::info;

use super::util::{format_coins, format_coins_f64};

/// ` → +123,456 profit` in the bot's chat colours.
pub(crate) fn profit_suffix(profit: i64) -> String {
    let (color, sign) = if profit >= 0 {
        ("§a", "+")
    } else {
        ("§c", "")
    };
    format!(" §7→ {}{}{}§7 profit", color, sign, format_coins(profit))
}

fn rounded_profit(sale: &SaleReport) -> Option<i64> {
    sale.profit.map(|p| p.round() as i64)
}

/// Book one ledger event. Every sale with a known cost goes into the session
/// BZ total here, once, when Hypixel's line arrives; the "order collected"
/// report only displays a sell claim's profit (see
/// `bazaar_ledger::take_recent_sell_claim`). Instasells have no collect event,
/// so their chat line is printed here.
pub(crate) fn report_ledger_event(
    ev: &LedgerChatEvent,
    profit_tracker: &ProfitTracker,
    chat_tx: &broadcast::Sender<String>,
    digest: bool,
    purse: impl FnOnce() -> Option<u64>,
) {
    match ev {
        LedgerChatEvent::BuyClaim {
            item,
            count,
            price_each,
        } => {
            info!(
                "[BazaarLedger] BUY {} — {} x {:.1} coins/unit",
                item, count, price_each
            );
        }
        LedgerChatEvent::SellClaim(sale) => match rounded_profit(sale) {
            Some(p) => {
                profit_tracker.record_bz_profit(p);
                if digest {
                    frikadellen_baf::webhook::digest_bazaar_profit(p);
                }
                info!(
                    "[BazaarLedger] SELL {} — {} units, received: {:.0}, cost: {:.0}, profit: {}",
                    sale.item, sale.count, sale.coins, sale.cost, p
                );
            }
            None => info!(
                "[BazaarLedger] SELL {} — {} units, received: {:.0}, cost unknown (known part {:.0})",
                sale.item, sale.count, sale.coins, sale.cost
            ),
        },
        LedgerChatEvent::Instasell(sale) => {
            let profit = rounded_profit(sale);
            if let Some(p) = profit {
                profit_tracker.record_bz_profit(p);
            }
            info!(
                "[BazaarLedger] INSTASELL {} — {} units, received: {:.0}, cost: {:.0}, profit: {}",
                sale.item,
                sale.count,
                sale.coins,
                sale.cost,
                profit.map_or_else(|| "unknown".to_string(), |p| p.to_string())
            );
            let msg = format!(
                "§f[§4BAF§f]: §e⚡ [BZ] Instasold §r{}x {}§7 for §6{}§7 coins{}",
                sale.count,
                sale.item,
                format_coins_f64(sale.coins),
                profit.map_or_else(|| " §7(cost unknown)".to_string(), profit_suffix)
            );
            print_mc_chat(&msg);
            let _ = chat_tx.send(msg);
            if digest {
                frikadellen_baf::webhook::digest_instasell(
                    sale.coins.max(0.0).round() as u64,
                    profit,
                    purse(),
                );
            }
        }
    }
}

//! Reporting of collected auction sales (`ah_ledger`): session AH profit, log
//! and in-game chat.

use frikadellen_baf::ah_ledger::CollectReport;
use frikadellen_baf::logging::print_mc_chat;
use frikadellen_baf::profit::ProfitTracker;
use tokio::sync::broadcast;
use tracing::{info, warn};

use super::bazaar_report::profit_suffix;
use super::util::format_coins;

/// Add a collected sale to the session AH total. This is the only place that
/// total grows; a sale with an unknown buy price is reported but not added.
pub(crate) fn report_ah_collect(
    sale: &CollectReport,
    profit_tracker: &ProfitTracker,
    chat_tx: &broadcast::Sender<String>,
) {
    match (sale.profit, sale.cost) {
        (Some(profit), Some(cost)) => {
            profit_tracker.record_ah_profit(profit);
            info!(
                "[AhLedger] SOLD {} — received: {}, cost: {}, listing fees: {}, profit: {}",
                sale.item, sale.coins, cost, sale.fees, profit
            );
        }
        _ => warn!(
            "[AhLedger] SOLD {} — received: {}, buy price unknown, not counted as profit",
            sale.item, sale.coins
        ),
    }
    let msg = format!(
        "§f[§4BAF§f]: §6💰 [AH] Collected §6{}§7 coins for §r{}{}",
        format_coins(sale.coins as i64),
        sale.item,
        sale.profit
            .map_or_else(|| " §7(cost unknown)".to_string(), profit_suffix)
    );
    print_mc_chat(&msg);
    let _ = chat_tx.send(msg);
}

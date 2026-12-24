//! Which inventory item an AH listing is for, and which listing wins.
//!
//! * **Identity.** Coflnet's createAuction names a slot, but items move
//!   between its message and the listing. The slot can hold another item by
//!   then, which would go up at the wrong price. A listing is
//!   therefore resolved by item uuid, then by exact name ([`resolve_listing`]),
//!   and not made at all when neither is found.
//! * **Precedence.** A cancel or listing asked for in the web panel (or by a
//!   script using its API) holds back Coflnet's own listing of that
//!   item for [`MANUAL_HOLD`], which used to go up first at another price. The
//!   held listing is only delayed, never
//!   dropped, so an item the panel gave up on still gets listed.
//! * **Fresh claims.** Notes the last createAuction per item, so a claimed
//!   flip Coflnet hasn't asked to list yet triggers one inventory request.

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::time::{Duration, Instant};

// ── Identity ─────────────────────────────────────────────────

/// One stack in the player's inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldItem {
    /// Mineflayer inventory slot (9-44).
    pub slot: usize,
    /// Display name, colour codes allowed.
    pub name: Option<String>,
    /// SkyBlock item uuid; stackable items have none.
    pub uuid: Option<String>,
    pub count: i64,
}

/// Whether Coflnet's item id is an item uuid. Items without one come with
/// their bare tag instead ("RUNE", "GOLD_GIFT").
pub fn is_item_uuid(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok()
}

/// The item uuid in an item's custom data (with or without the old
/// "ExtraAttributes" level).
pub fn uuid_in_custom_data(data: &serde_json::Value) -> Option<String> {
    data.get("ExtraAttributes")
        .and_then(|e| e.get("uuid"))
        .or_else(|| data.get("uuid"))
        .and_then(|u| u.as_str())
        .map(str::to_string)
}

/// The player's items in the bot's cached inventory JSON.
pub fn held_items(inventory_json: &str) -> Vec<HeldItem> {
    let Ok(inv) = serde_json::from_str::<serde_json::Value>(inventory_json) else {
        return Vec::new();
    };
    let Some(slots) = inv.get("slots").and_then(|s| s.as_array()) else {
        return Vec::new();
    };
    slots
        .iter()
        .enumerate()
        .filter(|(i, it)| (9..=44).contains(i) && it.is_object())
        .map(|(slot, it)| HeldItem {
            slot,
            name: it
                .get("displayName")
                .and_then(|n| n.as_str())
                .map(str::to_string),
            uuid: it
                .get("nbt")
                .and_then(|n| n.get("minecraft:custom_data"))
                .and_then(|cd| {
                    cd.get("nbt")
                        .and_then(uuid_in_custom_data)
                        .or_else(|| uuid_in_custom_data(cd))
                }),
            count: it.get("count").and_then(|c| c.as_i64()).unwrap_or(1),
        })
        .collect()
}

/// The held item a listing is for: the one with the listing's uuid; without a
/// (readable) uuid the one in the given slot if its name is exactly the
/// listing's, else the first with exactly that name. `None` = not held, or
/// not certain: don't list.
pub fn resolve_listing<'a>(
    held: &'a [HeldItem],
    item_name: &str,
    slot: Option<u64>,
    item_id: Option<&str>,
) -> Option<&'a HeldItem> {
    if let Some(id) = item_id.filter(|i| is_item_uuid(i)) {
        let found = held.iter().find(|h| {
            h.uuid
                .as_deref()
                .is_some_and(|u| u.eq_ignore_ascii_case(id))
        });
        // Uuids are readable and this one isn't here: already listed or gone.
        // A same-named copy is a different item with its own price.
        if found.is_some() || held.iter().any(|h| h.uuid.is_some()) {
            return found;
        }
    }
    let wanted = crate::challenge::item_key(item_name);
    if wanted.is_empty() {
        return None;
    }
    let same = |h: &&HeldItem| {
        h.name
            .as_deref()
            .is_some_and(|n| crate::challenge::item_key(n) == wanted)
    };
    held.iter()
        .filter(|h| slot == Some(h.slot as u64))
        .find(same)
        .or_else(|| held.iter().find(same))
}

/// The item a panel listing means: the one in `slot`, if its name is
/// `item_name` apart from decoration (Coflnet names, which API scripts may
/// send, can lack stars the item has).
pub fn panel_item<'a>(held: &'a [HeldItem], item_name: &str, slot: u64) -> Option<&'a HeldItem> {
    let wanted = name_key(item_name);
    held.iter().find(|h| {
        h.slot as u64 == slot
            && !wanted.is_empty()
            && h.name.as_deref().is_some_and(|n| name_key(n) == wanted)
    })
}

/// Whether `name` starts with a stack count ("3x "): its price is for the
/// whole stack.
pub fn has_count_prefix(name: &str) -> bool {
    let clean = crate::utils::remove_minecraft_colors(name);
    clean
        .trim()
        .split_once("x ")
        .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

// ── Panel listings before Coflnet's ──────────────────────────

/// How long after a panel cancel or listing Coflnet's listing of the same
/// item waits. Long enough for a script to cancel and list again; a repeated
/// listing starts a new hold.
pub const MANUAL_HOLD: Duration = Duration::from_secs(90);
/// Expired holds are kept this long, so a cancel that waited in the queue
/// can still be renewed when it goes through.
const HOLD_KEEP: Duration = Duration::from_secs(300);

/// (item uuid or [`name_key`], hold end).
static HOLDS: Lazy<Mutex<Vec<(String, Instant)>>> = Lazy::new(Default::default);
/// Items whose held listing is already waiting to be queued again.
static DEFERRED: Lazy<Mutex<Vec<String>>> = Lazy::new(Default::default);

/// Name without markers, stars, reforge symbols and punctuation.
fn name_key(name: &str) -> String {
    crate::auction_ownership::normalize_item_name(&crate::challenge::item_key(name))
}

/// What a listing is held under: its uuid, else its name.
fn listing_key(item_name: &str, item_id: Option<&str>) -> String {
    match item_id.filter(|i| is_item_uuid(i)) {
        Some(id) => id.to_ascii_lowercase(),
        None => name_key(item_name),
    }
}

fn hold(key: String) {
    if key.is_empty() {
        return;
    }
    let now = Instant::now();
    let mut holds = HOLDS.lock();
    holds.retain(|(k, until)| *k != key && now.saturating_duration_since(*until) < HOLD_KEEP);
    holds.push((key, now + MANUAL_HOLD));
}

/// The panel asked to cancel an auction. Its uuid isn't known here, so every
/// item of that name is held.
pub fn note_panel_cancel(item_name: &str) {
    hold(name_key(item_name));
}

/// An auction was cancelled: renew the hold if the panel asked for it.
pub fn note_cancelled(item_name: &str) {
    let key = name_key(item_name);
    let asked = HOLDS.lock().iter().any(|(k, _)| *k == key);
    if asked {
        hold(key);
    }
}

/// The panel asked to list an item, or that listing is starting now.
pub fn note_panel_listing(item_name: &str, item_id: Option<&str>) {
    hold(listing_key(item_name, item_id));
}

/// How much longer Coflnet's listing of this item has to wait.
pub fn hold_left(item_name: &str, item_id: Option<&str>) -> Option<Duration> {
    let (by_name, by_id) = (name_key(item_name), listing_key(item_name, item_id));
    let now = Instant::now();
    HOLDS
        .lock()
        .iter()
        .filter(|(k, until)| (*k == by_name || *k == by_id) && *until > now)
        .map(|(_, until)| *until - now)
        .max()
}

/// Reserve the one delayed listing this item may have; false if one is
/// already waiting. Released by [`end_deferral`].
pub fn start_deferral(item_name: &str, item_id: Option<&str>) -> bool {
    let key = listing_key(item_name, item_id);
    let mut deferred = DEFERRED.lock();
    if deferred.contains(&key) {
        return false;
    }
    deferred.push(key);
    true
}

pub fn end_deferral(item_name: &str, item_id: Option<&str>) {
    let key = listing_key(item_name, item_id);
    DEFERRED.lock().retain(|k| *k != key);
}

// ── Claimed flips Coflnet hasn't asked to list ───────────────

/// How long after "You claimed ..." Coflnet gets to send createAuction by
/// itself (normally about 2 s after it reads the inventory).
pub const CLAIM_LISTING_GRACE: Duration = Duration::from_secs(15);

/// ([`name_key`], when) of recent createAuction messages.
static CREATE_AUCTIONS: Lazy<Mutex<Vec<(String, Instant)>>> = Lazy::new(Default::default);
static LAST_CLAIM_REQUEST: Lazy<Mutex<Option<Instant>>> = Lazy::new(Default::default);

/// The item of a "You claimed <item> from <seller>'s auction!" chat line.
pub fn claimed_item(clean_chat: &str) -> Option<&str> {
    let rest = clean_chat.trim().strip_prefix("You claimed ")?;
    let (item, _) = rest.strip_suffix("'s auction!")?.rsplit_once(" from ")?;
    let item = item.trim();
    (!item.is_empty()).then_some(item)
}

/// Coflnet asked to list this item.
pub fn note_create_auction(item_name: &str) {
    let mut seen = CREATE_AUCTIONS.lock();
    seen.retain(|(_, at)| at.elapsed() < HOLD_KEEP);
    seen.push((name_key(item_name), Instant::now()));
}

/// Whether to ask Coflnet to read the inventory for an item claimed at
/// `claimed_at`: not if it has asked to list it since, nor if another claim's
/// request has gone out since. A `true` counts as that request.
pub fn needs_listing_request(item_name: &str, claimed_at: Instant) -> bool {
    let key = name_key(item_name);
    let asked = CREATE_AUCTIONS
        .lock()
        .iter()
        .any(|(k, at)| *k == key && *at >= claimed_at);
    if asked {
        return false;
    }
    let mut last = LAST_CLAIM_REQUEST.lock();
    if last.is_some_and(|at| at >= claimed_at) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELMET: &str = "00000000-0000-4000-8000-000000000001";
    const TIGER: &str = "00000000-0000-4000-8000-000000000002";

    fn item(slot: usize, name: &str, uuid: Option<&str>) -> HeldItem {
        HeldItem {
            slot,
            name: Some(name.to_string()),
            uuid: uuid.map(str::to_string),
            count: 1,
        }
    }

    fn slot_of(held: &[HeldItem], name: &str, slot: u64, id: Option<&str>) -> Option<usize> {
        resolve_listing(held, name, Some(slot), id).map(|h| h.slot)
    }

    #[test]
    fn a_listing_never_takes_another_item() {
        // The Tiger's slot holds the helmet by now.
        let held = [item(36, "§6Mantid Helianthus Helmet", Some(HELMET))];
        assert_eq!(slot_of(&held, "[Lvl 100] Tiger", 36, Some(TIGER)), None);
        assert_eq!(slot_of(&held, "[Lvl 100] Tiger", 36, None), None);
        // A same-named copy with another uuid is not the item either.
        let held = [item(36, "[Lvl 100] Tiger", Some(HELMET))];
        assert_eq!(slot_of(&held, "[Lvl 100] Tiger", 36, Some(TIGER)), None);
        assert_eq!(slot_of(&[], "[Lvl 100] Tiger", 36, Some(TIGER)), None);
    }

    #[test]
    fn a_moved_item_is_listed_from_where_it_is() {
        let held = [
            item(20, "[Lvl 100] Tiger", Some(TIGER)),
            item(36, "Mantid Helianthus Helmet", Some(HELMET)),
        ];
        // Coflnet's name markers don't matter.
        assert_eq!(
            slot_of(&held, "[Lvl 100] Tiger!", 36, Some(TIGER)),
            Some(20)
        );
        assert_eq!(slot_of(&held, "[Lvl 100] Tiger-us", 36, None), Some(20));
    }

    #[test]
    fn items_without_a_uuid_go_by_exact_name() {
        let held = [
            item(12, "◆ Enchant Rune II", None),
            item(13, "◆ Enchant Rune III", None),
            item(43, "§7◆ Enchant Rune III", None),
        ];
        assert_eq!(
            slot_of(&held, "◆ Enchant Rune III", 43, Some("RUNE")),
            Some(43)
        );
        assert_eq!(
            slot_of(&held, "◆ Enchant Rune III", 12, Some("RUNE")),
            Some(13)
        );
        assert_eq!(slot_of(&held, "◆ Enchant Rune", 12, Some("RUNE")), None);
        // No uuid readable at all: the exact name decides.
        assert_eq!(
            slot_of(&held, "◆ Enchant Rune II", 12, Some(TIGER)),
            Some(12)
        );
        assert_eq!(slot_of(&held, "", 12, None), None);
        assert!(!is_item_uuid("RUNE") && is_item_uuid(TIGER));
    }

    #[test]
    fn inventory_json_gives_names_uuids_and_counts() {
        let mut slots = vec![serde_json::Value::Null; 46];
        slots[10] = serde_json::json!({"displayName": "A", "count": 1,
            "nbt": {"minecraft:custom_data": {"nbt": {"ExtraAttributes": {"uuid": HELMET}}}}});
        slots[11] = serde_json::json!({"displayName": "B", "count": 1,
            "nbt": {"minecraft:custom_data": {"id": "PET", "uuid": TIGER}}});
        slots[12] = serde_json::json!({"displayName": "C", "count": 5, "nbt": null});
        let held = held_items(&serde_json::json!({ "slots": slots }).to_string());
        assert_eq!(held.len(), 3);
        assert_eq!(held[0], item(10, "A", Some(HELMET)));
        assert_eq!(held[1], item(11, "B", Some(TIGER)));
        assert_eq!((held[2].slot, held[2].count, &held[2].uuid), (12, 5, &None));
        assert!(held_items("not json").is_empty());
    }

    #[test]
    fn a_panel_listing_may_leave_out_the_stars() {
        let held = [item(30, "Glowstone Gauntlet ✪✪✪✪✪", Some(HELMET))];
        assert!(panel_item(&held, "Glowstone Gauntlet ", 30).is_some());
        assert!(panel_item(&held, "Glowstone Gauntlet", 31).is_none());
        assert!(panel_item(&held, "Magma Gauntlet", 30).is_none());
    }

    #[test]
    fn panel_actions_hold_back_coflnets_listing() {
        const ID: &str = "2d703744-71f6-4932-aa7b-6ee092b36dd3";
        assert_eq!(hold_left("Hold Test Sword", Some(ID)), None);
        note_cancelled("Hold Test Sword");
        assert_eq!(hold_left("Hold Test Sword", Some(ID)), None);
        // A cancel holds the name, whatever stars or marker it carries.
        note_panel_cancel("Hold Test Sword");
        assert!(hold_left("Hold Test Sword ✪✪✪!", Some(ID)).is_some_and(|d| d <= MANUAL_HOLD));
        // A listing with a uuid holds only that copy.
        note_panel_listing("Hold Test Bow", Some(ID));
        assert!(hold_left("Hold Test Bow", Some(ID)).is_some());
        assert_eq!(hold_left("Hold Test Bow", Some(HELMET)), None);
        assert_eq!(hold_left("Hold Test Bow", None), None);
        // One delayed listing per item.
        assert!(start_deferral("Hold Test Bow", Some(ID)));
        assert!(!start_deferral("Hold Test Bow", Some(ID)));
        end_deferral("Hold Test Bow", Some(ID));
        assert!(start_deferral("Hold Test Bow", Some(ID)));
    }

    #[test]
    fn a_claim_asks_for_a_listing_once() {
        assert_eq!(
            claimed_item("You claimed Sword from the End from [VIP] Some_Player_'s auction!"),
            Some("Sword from the End")
        );
        assert_eq!(claimed_item("You claimed 5x Foo!"), None);
        let claimed = Instant::now();
        note_create_auction("Claim Test Sword!");
        assert!(!needs_listing_request("Claim Test Sword", claimed));
        assert!(needs_listing_request("Claim Test Bow", claimed));
        // That request covers everything claimed before it.
        assert!(!needs_listing_request("Claim Test Shield", claimed));
    }

    #[test]
    fn stack_prices_are_recognised() {
        assert!(has_count_prefix("§f3x Goblin Omelette"));
        assert!(!has_count_prefix("Goblin Omelette"));
        assert!(!has_count_prefix("Phoenix x Wing"));
    }
}

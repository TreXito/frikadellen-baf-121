//! A shift-click on a chest menu moves the stack where vanilla moves it.
//!
//! Vanilla's `ChestMenu.quickMoveStack` sends a chest slot into the player
//! inventory with `moveItemStackTo(stack, rows * 9, slots.size(), true)`:
//! back to front, topping up matching stacks first, so a single item lands on
//! hotbar slot 8. azalea fills front to back, so its predicted
//! `changed_slots` named a slot a vanilla client never touches. The drill
//! part-out shift-clicks the Drill Anvil input (slot 29 of a 6-row chest).

use azalea::registry::builtin::ItemKind;
use azalea_inventory::{ItemStack, ItemStackData};
use frikadellen_baf::bot::vanilla_menu::chest_shift_click;

const SIX_ROWS: usize = 54;
const LAST_HOTBAR: usize = SIX_ROWS + 36 - 1;

fn six_row_chest() -> Vec<ItemStack> {
    vec![ItemStack::Empty; SIX_ROWS + 36]
}

fn stack(kind: ItemKind, count: i32) -> ItemStack {
    ItemStack::from(ItemStackData::new(kind, count))
}

#[test]
fn a_single_item_lands_on_the_last_hotbar_slot() {
    let mut slots = six_row_chest();
    slots[29] = stack(ItemKind::DiamondPickaxe, 1);
    chest_shift_click(&mut slots, SIX_ROWS, 29);
    assert!(!slots[29].is_present());
    assert_eq!(slots[LAST_HOTBAR].kind(), ItemKind::DiamondPickaxe);
    let filled: Vec<usize> = (0..slots.len())
        .filter(|&i| slots[i].is_present())
        .collect();
    assert_eq!(filled, vec![LAST_HOTBAR]);
}

#[test]
fn an_occupied_last_slot_pushes_it_one_back() {
    let mut slots = six_row_chest();
    slots[LAST_HOTBAR] = stack(ItemKind::Stone, 1);
    slots[29] = stack(ItemKind::DiamondPickaxe, 1);
    chest_shift_click(&mut slots, SIX_ROWS, 29);
    assert_eq!(slots[LAST_HOTBAR - 1].kind(), ItemKind::DiamondPickaxe);
    assert_eq!(slots[LAST_HOTBAR].kind(), ItemKind::Stone);
}

#[test]
fn matching_stacks_are_topped_up_before_an_empty_slot() {
    let mut slots = six_row_chest();
    slots[0] = stack(ItemKind::Stone, 10);
    slots[SIX_ROWS + 6] = stack(ItemKind::Stone, 60);
    chest_shift_click(&mut slots, SIX_ROWS, 0);
    assert!(!slots[0].is_present());
    assert_eq!(slots[SIX_ROWS + 6].count(), 64);
    assert_eq!(slots[LAST_HOTBAR].count(), 6);
}

#[test]
fn a_player_slot_goes_to_the_first_chest_slot() {
    let mut slots = six_row_chest();
    slots[SIX_ROWS + 3] = stack(ItemKind::DiamondPickaxe, 1);
    chest_shift_click(&mut slots, SIX_ROWS, SIX_ROWS + 3);
    assert_eq!(slots[0].kind(), ItemKind::DiamondPickaxe);
    assert!(!slots[SIX_ROWS + 3].is_present());
}

#[test]
fn nothing_moves_when_there_is_no_room() {
    let mut slots = six_row_chest();
    for slot in slots.iter_mut().skip(SIX_ROWS) {
        *slot = stack(ItemKind::Dirt, 64);
    }
    slots[29] = stack(ItemKind::DiamondPickaxe, 1);
    let before = slots.clone();
    chest_shift_click(&mut slots, SIX_ROWS, 29);
    assert_eq!(slots, before);
}

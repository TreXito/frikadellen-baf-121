//! Container clicks simulated the way vanilla 26.3 runs them, where azalea's
//! simulation differs.
//!
//! azalea's `Menu::quick_move_stack` moves a chest slot into the player
//! inventory front to back, main inventory first. Vanilla's
//! `ChestMenu.quickMoveStack` calls `moveItemStackTo(stack, rows * 9,
//! slots.size(), true)`: back to front, so the stack lands on hotbar slot 8
//! first. A shift-click predicted with azalea names a destination slot a
//! vanilla client would not have touched.

use azalea_inventory::components::{Damage, MaxDamage, MaxStackSize};
use azalea_inventory::{ItemStack, ItemStackData, Menu};

/// vanilla `ItemStack.getMaxStackSize`
fn max_stack_size(item: &ItemStackData) -> i32 {
    item.get_component::<MaxStackSize>()
        .map(|c| c.count)
        .unwrap_or(64)
}

/// vanilla `ItemStack.isStackable`: more than one fits, and it is not a
/// damaged tool
fn is_stackable(item: &ItemStackData) -> bool {
    let damaged = item.get_component::<MaxDamage>().is_some()
        && item.get_component::<Damage>().is_some_and(|d| d.amount > 0);
    max_stack_size(item) > 1 && !damaged
}

/// vanilla `AbstractContainerMenu.moveItemStackTo` over `slots[start..end]`.
/// Chest and player-inventory slots take any item, and their limit is the
/// item's own (containers allow 99).
fn move_item_stack_to(
    slots: &mut [ItemStack],
    stack: &mut ItemStackData,
    start: usize,
    end: usize,
    backwards: bool,
) -> bool {
    let order: Vec<usize> = if backwards {
        (start..end).rev().collect()
    } else {
        (start..end).collect()
    };
    let mut changed = false;

    if is_stackable(stack) {
        for &index in &order {
            if stack.count <= 0 {
                break;
            }
            if let ItemStack::Present(target) = &mut slots[index] {
                if target.is_same_item_and_components(stack) {
                    let max = max_stack_size(target);
                    let total = target.count + stack.count;
                    if total <= max {
                        stack.count = 0;
                        target.count = total;
                        changed = true;
                    } else if target.count < max {
                        stack.count -= max - target.count;
                        target.count = max;
                        changed = true;
                    }
                }
            }
        }
    }

    if stack.count > 0 {
        for &index in &order {
            if !slots[index].is_present() {
                let mut placed = stack.clone();
                placed.count = stack.count.min(max_stack_size(stack));
                stack.count -= placed.count;
                slots[index] = ItemStack::from(placed);
                changed = true;
                break;
            }
        }
    }

    changed
}

/// vanilla `ChestMenu.quickMoveStack`: returns a copy of the clicked stack,
/// or empty when nothing moved.
fn chest_quick_move_stack(
    slots: &mut [ItemStack],
    container_slots: usize,
    index: usize,
) -> ItemStack {
    let ItemStack::Present(mut stack) = slots[index].clone() else {
        return ItemStack::Empty;
    };
    let clicked = ItemStack::Present(stack.clone());
    let end = slots.len();
    let moved = if index < container_slots {
        move_item_stack_to(slots, &mut stack, container_slots, end, true)
    } else {
        move_item_stack_to(slots, &mut stack, 0, container_slots, false)
    };
    if !moved {
        return ItemStack::Empty;
    }
    slots[index] = ItemStack::from(stack);
    clicked
}

/// A shift-click on slot `index` of a chest menu with `container_slots`
/// container slots followed by the player's 36, as vanilla's `doClick` runs
/// QUICK_MOVE: `quickMoveStack` again while the slot still holds the same
/// item.
pub fn chest_shift_click(slots: &mut [ItemStack], container_slots: usize, index: usize) {
    if index >= slots.len() {
        return;
    }
    let mut moved = chest_quick_move_stack(slots, container_slots, index);
    while let ItemStack::Present(last) = &moved {
        match &slots[index] {
            ItemStack::Present(still) if still.kind == last.kind => {}
            _ => break,
        }
        moved = chest_quick_move_stack(slots, container_slots, index);
    }
}

/// Whether `menu` is a plain chest menu (`ChestMenu` in vanilla), the kind
/// every Hypixel GUI uses.
pub fn is_chest_menu(menu: &Menu) -> bool {
    matches!(
        menu,
        Menu::Generic9x1 { .. }
            | Menu::Generic9x2 { .. }
            | Menu::Generic9x3 { .. }
            | Menu::Generic9x4 { .. }
            | Menu::Generic9x5 { .. }
            | Menu::Generic9x6 { .. }
    )
}

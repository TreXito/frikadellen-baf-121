/// The inventory that must still be open when the click is queued.
#[derive(Clone, Copy, Debug)]
pub(super) enum Target {
    Open(u8, i16),
    SkipFrom(u8),
}

impl Target {
    pub(super) fn resolve(self, open: Option<i32>) -> Option<(u8, i16)> {
        let expected = match self {
            Self::Open(id, _) | Self::SkipFrom(id) => id,
        };
        if open != Some(i32::from(expected)) {
            return None;
        }
        match self {
            Self::Open(id, slot) => Some((id, slot)),
            Self::SkipFrom(0) => None,
            Self::SkipFrom(id) => Some((next_container_id(id), 11)),
        }
    }
}

pub(super) fn purchase_active(start: u64, current: u64, purchasing: bool) -> bool {
    purchasing && start == current
}

pub(super) fn auction_preview(title: &str) -> bool {
    matches!(title.trim(), "Create Auction" | "Create BIN Auction")
}

/// The container id Hypixel will give the next window. Hypixel numbers
/// containers 1..=100 and wraps 100 -> 1 (measured on 79 bot logs, 37 of 37
/// wraps), so predicting `id + 1` up to 255 sends a click for container 101,
/// which never exists.
pub(super) fn next_container_id(window_id: u8) -> u8 {
    if window_id >= 100 {
        1
    } else {
        window_id + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_buy_after_open_23() {
        let buy = Target::Open(22, 31);
        assert_eq!(buy.resolve(Some(22)), Some((22, 31)));
        assert_eq!(buy.resolve(Some(23)), None);
        assert_eq!(Target::Open(23, 11).resolve(Some(23)), Some((23, 11)));
    }

    #[test]
    fn skip_requires_original_view() {
        assert_eq!(Target::Open(23, 11).resolve(Some(22)), None);
        assert_eq!(Target::SkipFrom(22).resolve(Some(22)), Some((23, 11)));
        assert_eq!(Target::SkipFrom(22).resolve(Some(23)), None);
        assert_eq!(Target::SkipFrom(100).resolve(Some(100)), Some((1, 11)));
    }

    #[test]
    fn transfer_or_close_cancels_both() {
        for open in [None, Some(0), Some(278)] {
            assert_eq!(Target::Open(22, 31).resolve(open), None);
            assert_eq!(Target::SkipFrom(22).resolve(open), None);
        }
    }

    #[test]
    fn stale_retry_cannot_follow_new_command() {
        assert!(purchase_active(4, 4, true));
        assert!(!purchase_active(4, 4, false));
        assert!(!purchase_active(4, 5, true));
    }

    #[test]
    fn recovery_only_in_creation_menu() {
        assert!(auction_preview("Create BIN Auction"));
        assert!(auction_preview("Create Auction"));
        assert!(!auction_preview("Confirm Purchase"));
        assert!(!auction_preview("BIN Auction View"));
    }
}

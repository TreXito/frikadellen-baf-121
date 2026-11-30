//! Chat packets carry the checksum vanilla computes over its last-seen list.
//!
//! Vanilla's `LastSeenMessages.computeChecksum` starts at 1, folds each
//! acknowledged signature in as `31 * acc + sig.checksum()`, and maps a zero
//! byte to 1. A vanilla client therefore never sends checksum 0, which the
//! server reads as "ignore". azalea used `Default`, so every chat message we
//! sent had checksum 0, a byte only a non-vanilla client writes.

use azalea_client::client_chat::handler::{empty_last_seen_update, last_seen_checksum};

#[test]
fn nothing_seen_sends_vanillas_checksum_one() {
    let update = empty_last_seen_update();
    assert_eq!(update.checksum, 1);
    assert_eq!(update.offset, 0);
}

#[test]
fn a_zero_checksum_byte_is_sent_as_one() {
    // 1 * 31 + (-31) == 0, so the raw byte is 0 and vanilla sends 1
    assert_eq!(last_seen_checksum([-31]), 1);
}

#[test]
fn checksum_folds_like_vanilla() {
    // ((1 * 31 + 5) * 31 + 7) = 1123, low byte 0x63
    assert_eq!(last_seen_checksum([5, 7]), (1123_i32 as u8));
}

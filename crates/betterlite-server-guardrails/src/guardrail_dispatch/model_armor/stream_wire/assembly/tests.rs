#![cfg(test)]

use std::time::{Duration, UNIX_EPOCH};

use super::unix_seconds;

#[test]
fn assembly_created_counts_whole_seconds_since_the_epoch() {
    let now = UNIX_EPOCH + Duration::from_millis(1_700_000_500_999);
    assert_eq!(unix_seconds(now), 1_700_000_500);
}

#[test]
fn assembly_created_is_zero_before_the_epoch() {
    assert_eq!(unix_seconds(UNIX_EPOCH - Duration::from_secs(5)), 0);
}

#![cfg(test)]

use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn now_seconds_is_the_current_unix_time() {
    let before = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the time is after the epoch")
            .as_secs(),
    )
    .expect("the time fits in i64");
    let stamped = super::now_seconds();
    let after = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the time is after the epoch")
            .as_secs(),
    )
    .expect("the time fits in i64");
    assert!((before..=after).contains(&stamped));
}

#![cfg(test)]

use betterlite_db::migration_ledger::lock::JitterSource as _;

use super::NoJitter;

#[test]
fn no_jitter_returns_zero_delay() {
    assert_eq!(
        NoJitter.uniform_nanos(1_000_u64),
        0,
        "the write retry never sleeps on a random delay"
    );
}

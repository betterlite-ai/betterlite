#![cfg(test)]

use betterlite_db::migration_ledger::lock::JitterSource as _;

use super::NoJitter;

#[test]
fn no_jitter_draws_zero_nanos() {
    assert_eq!(NoJitter.uniform_nanos(10), 0);
}

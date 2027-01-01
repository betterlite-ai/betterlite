use std::time::Duration;

use betterlite_db::spend_retention::batches::deadline::MAX_TIMEOUT_MS;

use crate::startup_checks::stores::deadline::statement_timeout_millis;

#[test]
fn statement_timeout_millis_hits_the_database_limit() {
    assert_eq!(statement_timeout_millis(Duration::ZERO), 1_u32);
    assert_eq!(statement_timeout_millis(Duration::from_micros(500)), 1_u32);
    assert_eq!(statement_timeout_millis(Duration::from_millis(50)), 50_u32);
    assert_eq!(
        statement_timeout_millis(Duration::from_secs(100_000_000)),
        MAX_TIMEOUT_MS
    );
}

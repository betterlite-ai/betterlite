use std::future::{pending, ready};
use std::time::Duration;

use betterlite_db::spend_retention::batches::deadline::MAX_TIMEOUT_MS;

use crate::startup_checks::stores::deadline::{
    StoreDeadlineError, deadline_budget, statement_timeout_millis, within_deadline,
};

#[test]
fn deadline_budget_treats_nonpositive_values_as_zero() {
    assert_eq!(
        deadline_budget("operation", 0.0_f64).unwrap(),
        Duration::ZERO
    );
    assert_eq!(
        deadline_budget("operation", -1.0_f64).unwrap(),
        Duration::ZERO
    );
}

#[test]
fn deadline_budget_rejects_unrepresentable_values() {
    assert!(matches!(
        deadline_budget("operation", f64::NAN).unwrap_err(),
        StoreDeadlineError::Unrepresentable { .. }
    ));
    assert!(matches!(
        deadline_budget("operation", f64::INFINITY).unwrap_err(),
        StoreDeadlineError::Unrepresentable { .. }
    ));
    assert!(matches!(
        deadline_budget("operation", 1.0e30_f64).unwrap_err(),
        StoreDeadlineError::Unrepresentable { .. }
    ));
    assert_eq!(
        deadline_budget("operation", 0.5_f64).unwrap(),
        Duration::from_millis(500)
    );
}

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

#[tokio::test]
async fn within_deadline_returns_work_output_and_bounds_pending_work() {
    let output = within_deadline("operation", 5.0_f64, ready(7_u32))
        .await
        .unwrap();
    assert_eq!(output, 7_u32);
    let elapsed = within_deadline("operation", 0.01_f64, pending::<()>())
        .await
        .unwrap_err();
    assert_eq!(elapsed.to_string(), "operation did not finish within 0.01s");
    let oversized = within_deadline("operation", 1.0e30_f64, pending::<()>())
        .await
        .unwrap_err();
    assert!(matches!(
        oversized,
        StoreDeadlineError::Unrepresentable { .. }
    ));
}

use std::sync::Arc;

use betterlite_auth::auth_user_lookup::ports::BudgetResetCalculator as _;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use jiff::tz::TimeZoneDatabase;

use crate::startup_checks::stores::budget_reset::BudgetResetPolicy;
use crate::startup_checks::stores::tests::support::{FixedClock, fixed_now};

#[test]
fn budget_reset_calculator_computes_the_next_reset_and_rejects_invalid_durations() {
    let policy = BudgetResetPolicy {
        settings: BudgetResetSettings::default(),
        database: TimeZoneDatabase::from_env(),
        clock: Arc::new(FixedClock(fixed_now())),
    };
    let reset = policy.reset_time("1d").unwrap();
    assert!(reset.utc() > fixed_now());
    let error = policy.reset_time("2mo").unwrap_err();
    assert!(
        error
            .message
            .contains("monthly resets only support one month")
    );
}

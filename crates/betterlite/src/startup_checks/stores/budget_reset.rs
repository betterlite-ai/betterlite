use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, PortError};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::compute_budget_reset_at;
use betterlite_core::duration::error::DurationError;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::budget_reset_policy::entity_reset::ResetSchedule;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

pub struct BudgetResetPolicy {
    settings: BudgetResetSettings,
    database: TimeZoneDatabase,
}

impl BudgetResetPolicy {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10294 wires this fixed constructor
    pub const fn new(settings: BudgetResetSettings, database: TimeZoneDatabase) -> Self {
        Self { settings, database }
    }
}

impl ResetSchedule for BudgetResetPolicy {
    type Failure = DurationError;

    fn next_reset_at(&self, budget_duration: &str) -> Result<DateTime<Utc>, Self::Failure> {
        compute_budget_reset_at(budget_duration, &self.settings, Utc::now(), &self.database)
            .map(|reset| reset.instant)
    }
}

impl BudgetResetCalculator for BudgetResetPolicy {
    fn reset_time(&self, budget_duration: &str) -> Result<Timestamp, PortError> {
        let instant = self
            .next_reset_at(budget_duration)
            .map_err(PortError::from_error)?;
        Ok(Timestamp::Aware(instant.fixed_offset()))
    }
}

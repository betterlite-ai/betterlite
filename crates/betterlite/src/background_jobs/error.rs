use betterlite_config::capture_rate::CaptureRateSettingsError;
use betterlite_server::alerting::spend_report_jobs::InvalidSpendReportFrequency;
use thiserror::Error;

use crate::cleanup_schedule::error::CleanupScheduleError;
use crate::job_scheduler::SchedulerError;
use crate::startup_checks::error::StartupCheckError;

#[derive(Debug, Error)]
pub enum BackgroundJobError {
    #[error(transparent)]
    Scheduler(#[from] SchedulerError),
    #[error(transparent)]
    Cleanup(#[from] CleanupScheduleError),
    #[error(transparent)]
    CaptureRate(#[from] CaptureRateSettingsError),
    #[error(transparent)]
    SpendReportFrequency(#[from] InvalidSpendReportFrequency),
    #[error(transparent)]
    Tuning(#[from] StartupCheckError),
    #[error(transparent)]
    TimeZone(#[from] jiff::Error),
    #[error("environment variable {name} has an invalid value")]
    InvalidEnv { name: String },
    #[error("general_settings.{name} has an invalid value")]
    InvalidSetting { name: String },
    #[error("{name}={value} is not a usable number of seconds")]
    InvalidInterval { name: String, value: i64 },
    #[error("{name}={value} is out of range")]
    InvalidValue { name: String, value: String },
    #[error(
        "general_settings.proxy_budget_rescheduler_max_time={maximum} is below proxy_budget_rescheduler_min_time={minimum}"
    )]
    BudgetRange { minimum: i64, maximum: i64 },
    #[error("{name} does not fit the scheduler's range")]
    OutOfRange { name: String },
}

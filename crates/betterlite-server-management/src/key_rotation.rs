pub mod fixtures;
pub mod manager;
pub mod ports;
pub mod postgres;
pub mod registration;

mod tests;

// the cron lock id, distinct from registration::SCHEDULER_ID as APScheduler's job id
pub const ROTATION_JOB_NAME: &str = "litellm_key_rotation_job";

// LITELLM_INTERNAL_JOBS_SERVICE_ACCOUNT_NAME, the principal fields and the changed-by value the job writes
pub const INTERNAL_JOBS_SERVICE_ACCOUNT: &str = "litellm_internal_jobs";

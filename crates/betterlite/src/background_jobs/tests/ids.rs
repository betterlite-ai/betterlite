use betterlite_models::capture_rate::CHECK_JOB_ID;

use crate::background_jobs::{
    MODEL_INFO_REFRESH_JOB_ID, PROMETHEUS_BUDGET_JOB_ID, SPEND_CAPTURE_CHECK_JOB_ID,
};

#[test]
fn the_job_ids_match_litellms_scheduler_ids() {
    assert_eq!(CHECK_JOB_ID, SPEND_CAPTURE_CHECK_JOB_ID);
    assert_eq!("prometheus_budget_metrics_job", PROMETHEUS_BUDGET_JOB_ID);
    assert_eq!("refresh_model_info", MODEL_INFO_REFRESH_JOB_ID);
}

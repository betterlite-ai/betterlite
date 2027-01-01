use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::RouteHooks;
use crate::api::fine_tuning_cancel::ports::{CancelError, CancelHooks, CancelJob, caught};
use crate::api::fine_tuning_routes::ports::{TuningHooks, TuningJob};

// the cancel route runs the same hooks; its cancelled job is the same record, so it takes the create route's replacement rule
#[async_trait]
impl CancelHooks for RouteHooks {
    async fn success(
        &self,
        data: &mut JsonMap,
        auth: &UserAPIKeyAuth,
        job: &CancelJob,
    ) -> Result<Option<CancelJob>, CancelError> {
        let replaced = TuningHooks::success(self, data, auth, &TuningJob::from(job)).await?;
        Ok(replaced.map(CancelJob::from))
    }

    async fn failure(&self, data: &JsonMap, auth: &UserAPIKeyAuth, error: &CancelError) {
        self.failed(data, auth, caught(error)).await;
    }

    fn success_status(&self, call_id: &str) {
        self.succeeded(call_id);
    }
}

impl From<&CancelJob> for TuningJob {
    fn from(cancelled: &CancelJob) -> Self {
        Self {
            job: cancelled.job.clone(),
            hidden: cancelled.hidden.clone(),
        }
    }
}

impl From<TuningJob> for CancelJob {
    fn from(replaced: TuningJob) -> Self {
        Self {
            job: replaced.job,
            hidden: replaced.hidden,
        }
    }
}

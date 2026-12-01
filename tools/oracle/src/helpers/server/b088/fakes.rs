use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::fine_tuning_create::CreateFineTuningJobCall;
use betterlite_core::api::fine_tuning_read::{FineTuningListCall, FineTuningRetrieveCall};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server::api::fine_tuning_routes::ports::{
    ResolvedModelExecutor, TuningError, TuningHooks, TuningJob, TuningPage, TuningSdk,
};
use serde_json::json;

use super::input::{ErrorSpec, HookReply, RouterReply, SdkReply};
use super::setup::{default_job, default_page, page_map};
use super::world::{
    Calls, create_record, helper_failure, job_reply, list_record, misuse, page_reply, raised,
    record, retrieve_record,
};

pub(crate) struct SdkFake {
    pub(crate) reply: SdkReply,
    pub(crate) error: ErrorSpec,
    pub(crate) calls: Calls,
}

#[async_trait]
impl TuningSdk for SdkFake {
    async fn create(
        &self,
        call: &CreateFineTuningJobCall,
    ) -> Result<Option<TuningJob>, TuningError> {
        record(&self.calls, create_record(call));
        job_reply(self.reply, &self.error)
    }

    async fn retrieve(
        &self,
        call: &FineTuningRetrieveCall,
    ) -> Result<Option<TuningJob>, TuningError> {
        record(&self.calls, retrieve_record(call));
        job_reply(self.reply, &self.error)
    }

    async fn list(&self, call: &FineTuningListCall) -> Result<Option<TuningPage>, TuningError> {
        record(&self.calls, list_record(call));
        page_reply(self.reply, &self.error)
    }
}

pub(crate) struct ExecutorFake {
    pub(crate) reply: RouterReply,
    pub(crate) calls: Calls,
}

#[async_trait]
impl ResolvedModelExecutor for ExecutorFake {
    async fn create(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<TuningJob>, TuningError> {
        record(
            &self.calls,
            json!({"operation": "create", "data": data, "unified_id": unified_id}),
        );
        match self.reply {
            RouterReply::Job => Ok(Some(
                default_job("ft_public", "m2").map_err(|error| helper_failure(*error))?,
            )),
            RouterReply::None => Ok(None),
            RouterReply::Absent | RouterReply::Page => Err(misuse("router", "create")),
        }
    }

    async fn retrieve(
        &self,
        data: &JsonMap,
        unified_id: &str,
    ) -> Result<Option<TuningJob>, TuningError> {
        record(
            &self.calls,
            json!({"operation": "retrieve", "data": data, "unified_id": unified_id}),
        );
        match self.reply {
            RouterReply::Job => Ok(Some(
                default_job("ft_public", "m2").map_err(|error| helper_failure(*error))?,
            )),
            RouterReply::None => Ok(None),
            RouterReply::Absent | RouterReply::Page => Err(misuse("router", "retrieve")),
        }
    }

    async fn list(
        &self,
        data: &JsonMap,
        after: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Option<JsonMap>, TuningError> {
        record(
            &self.calls,
            json!({"operation": "list", "data": data, "after": after, "limit": limit}),
        );
        match self.reply {
            RouterReply::Page => Ok(Some(page_map().map_err(|error| helper_failure(*error))?)),
            RouterReply::None => Ok(None),
            RouterReply::Absent | RouterReply::Job => Err(misuse("router", "list")),
        }
    }
}

pub(crate) struct HooksFake {
    pub(crate) reply: HookReply,
    pub(crate) error: Option<ErrorSpec>,
    pub(crate) successes: Calls,
    pub(crate) failures: Calls,
    pub(crate) statuses: Calls,
}

#[async_trait]
impl TuningHooks for HooksFake {
    async fn success(
        &self,
        data: &mut JsonMap,
        _auth: &UserAPIKeyAuth,
        job: &TuningJob,
    ) -> Result<Option<TuningJob>, TuningError> {
        record(&self.successes, json!({"data": data, "job_id": job.job.id}));
        if let Some(error) = &self.error {
            return Err(raised(error));
        }
        match self.reply {
            HookReply::Job => Ok(Some(
                default_job("ft_replaced", "m3").map_err(|error| helper_failure(*error))?,
            )),
            HookReply::Absent | HookReply::Other => Ok(None),
        }
    }

    async fn failure(&self, data: &JsonMap, _auth: &UserAPIKeyAuth, _error: &TuningError) {
        record(&self.failures, json!({"data": data}));
    }

    fn success_status(&self, call_id: &str) {
        record(
            &self.statuses,
            json!({"call_id": call_id, "status": "success"}),
        );
    }
}

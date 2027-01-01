mod read;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelCall;
use betterlite_core::api::fine_tuning_create::CreateFineTuningJobCall;
use betterlite_core::api::fine_tuning_read::{
    FineTuningListCall, FineTuningReadInput, FineTuningReadOutcome, FineTuningRetrieveCall,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::fine_tuning_dispatch::failure::TuningFailure;

use super::raised::Raised;
use super::services::TuningServices;
use crate::api::fine_tuning_cancel::ports::{CancelError, CancelJob, CancelSdk};
use crate::api::fine_tuning_routes::ports::{TuningError, TuningJob, TuningPage, TuningSdk};

const API_BASE: &str = "api_base";

// litellm.acreate_fine_tuning_job and its siblings for a call that names its provider, over the services the router executors share
pub struct SdkTuning {
    pub services: Arc<TuningServices>,
}

// the @client wrapper's _hidden_params on an SDK answer: no deployment id, and the api_base the call was sent with
fn hidden_params(api_base: Option<&str>) -> JsonMap {
    let mut hidden = JsonMap::new();
    if let Some(base) = api_base {
        hidden.insert(String::from(API_BASE), JsonValue::String(base.to_owned()));
    }
    hidden
}

#[async_trait]
impl TuningSdk for SdkTuning {
    async fn create(
        &self,
        call: &CreateFineTuningJobCall,
    ) -> Result<Option<TuningJob>, TuningError> {
        let hidden = hidden_params(call.params.api_base.as_deref());
        Box::pin(self.services.create_job(call))
            .await
            .map(|job| Some(TuningJob { job, hidden }))
            .map_err(|error| TuningError::from(Raised::from(TuningFailure::Create(error))))
    }

    async fn retrieve(
        &self,
        call: &FineTuningRetrieveCall,
    ) -> Result<Option<TuningJob>, TuningError> {
        Ok(self.retrieved(call).await?)
    }

    // alist_fine_tuning_jobs has no @client wrapper, so its page carries no hidden params
    async fn list(&self, call: &FineTuningListCall) -> Result<Option<TuningPage>, TuningError> {
        let input = FineTuningReadInput::AList(Box::new(call.clone()));
        let FineTuningReadOutcome::Page(page) = self.read(&input).await? else {
            return Ok(None);
        };
        let fields: JsonMap = transcode(&page.0).map_err(Raised::from)?;
        Ok(Some(TuningPage {
            page: fields,
            hidden: JsonMap::new(),
        }))
    }
}

#[async_trait]
impl CancelSdk for SdkTuning {
    async fn cancel(&self, call: &FineTuningCancelCall) -> Result<Option<CancelJob>, CancelError> {
        let hidden = hidden_params(call.params.api_base.as_deref());
        Box::pin(self.services.cancel.run(call))
            .await
            .map(|job| Some(CancelJob { job, hidden }))
            .map_err(|error| CancelError::from(Raised::from(TuningFailure::Cancel(error))))
    }
}

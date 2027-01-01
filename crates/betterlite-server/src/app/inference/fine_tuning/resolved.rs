use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::routes::CallType::{
    self, AcancelFineTuningJob, AcreateFineTuningJob, AlistFineTuningJobs, AretrieveFineTuningJob,
};
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::ports::IdSource;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use serde_json::Number;

use super::raised::{EXCEPTION, Raised};
use crate::api::batch_create_route::answer::split_answer;
use crate::api::fine_tuning_cancel::ports::{
    CancelError, CancelJob, ResolvedModelExecutor as CancelPort,
};
use crate::api::fine_tuning_routes::ports::{
    ResolvedModelExecutor as TuningPort, TuningError, TuningJob,
};
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::state::ServerState;

// llm_router's four fine-tuning calls, which the routes' unified-id and target-model branches send their data through
pub struct RouterTuning {
    pub(super) calls: Arc<RouterCalls>,
    pub(super) redactor: Arc<Redactor>,
    pub(super) ids: Arc<dyn IdSource>,
}

// LiteLLM's load_config builds a Router for every config, an empty model_list included, so the routes get Some; None only when the calls fail to build, which server startup refuses first
pub fn executor(state: &Arc<ServerState>) -> Option<Arc<RouterTuning>> {
    match router_calls(state) {
        Ok(calls) => Some(Arc::new(RouterTuning {
            calls: Arc::new(calls),
            redactor: Arc::clone(&state.redactor),
            ids: Arc::new(SdkRuntime {
                start: Instant::now(),
            }),
        })),
        Err(error) => {
            tracing::error!(%error, "the fine-tuning router calls could not be built");
            None
        }
    }
}

pub(super) fn split_outcome(
    name: &str,
    outcome: &GenericOutcome,
) -> Result<(JsonMap, JsonMap), Raised> {
    let GenericOutcome::Json(answer) = outcome else {
        return Err(Raised {
            class: EXCEPTION,
            message: format!("the router answered {name} without a JSON body"),
            status: None,
            param: None,
        });
    };
    split_answer(answer).map_err(Raised::from)
}

impl RouterTuning {
    // llm_router.<call>(**data): the route's map is the call's keyword arguments, and the JSON answer splits into the record and its hidden params
    async fn answer(
        &self,
        call_type: CallType,
        data: &JsonMap,
    ) -> Result<(JsonMap, JsonMap), Raised> {
        let name = <&str>::from(call_type);
        let args: RequestMap = transcode(data)?;
        // Each attempt updates the same call's deployment, including the retry after a provider failure.
        let model = text_of(&args, "model").unwrap_or_default();
        let id = text_of(&args, "litellm_call_id").unwrap_or_else(|| self.ids.next_call_id());
        let state =
            logging_state(&self.redactor, name, &model, &id, &args).map_err(|error| Raised {
                class: EXCEPTION,
                message: error.to_string(),
                status: None,
                param: None,
            })?;
        let request = GenericRequest {
            call_type: String::from(name),
            args,
            logging: Some(LoggingHandle {
                state: Arc::new(Mutex::new(state)),
                correlation: Arc::new(Mutex::new(CorrelationContext::default())),
                deferred: Arc::new(Mutex::new(None)),
            }),
            caller: None,
        };
        let outcome = Box::pin(self.calls.generic.generic_call(request)).await?;
        split_outcome(name, &outcome)
    }

    async fn job(&self, call_type: CallType, data: &JsonMap) -> Result<TuningJob, Raised> {
        let (record, hidden) = self.answer(call_type, data).await?;
        // the job decodes from a map: the workspace's arbitrary_precision breaks its untagged numbers when read from text
        let job = serde_json::from_value(JsonValue::Object(record))?;
        Ok(TuningJob { job, hidden })
    }
}

#[async_trait]
impl TuningPort for RouterTuning {
    async fn create(
        &self,
        data: &JsonMap,
        _unified_id: &str,
    ) -> Result<Option<TuningJob>, TuningError> {
        Ok(Some(self.job(AcreateFineTuningJob, data).await?))
    }

    async fn retrieve(
        &self,
        data: &JsonMap,
        _unified_id: &str,
    ) -> Result<Option<TuningJob>, TuningError> {
        Ok(Some(self.job(AretrieveFineTuningJob, data).await?))
    }

    // alist_fine_tuning_jobs(**data, after=after, limit=limit): a keyword the caller left out stays out of the arguments
    async fn list(
        &self,
        data: &JsonMap,
        after: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Option<JsonMap>, TuningError> {
        let mut args = data.clone();
        if let Some(cursor) = after {
            args.insert(String::from("after"), JsonValue::String(cursor.to_owned()));
        }
        if let Some(count) = limit {
            args.insert(
                String::from("limit"),
                JsonValue::Number(Number::from(count)),
            );
        }
        let (page, _hidden) = self.answer(AlistFineTuningJobs, &args).await?;
        Ok(Some(page))
    }
}

#[async_trait]
impl CancelPort for RouterTuning {
    async fn cancel(
        &self,
        data: &JsonMap,
        _unified_id: &str,
    ) -> Result<Option<CancelJob>, CancelError> {
        self.job(AcancelFineTuningJob, data)
            .await
            .map(|TuningJob { job, hidden }| Some(CancelJob { job, hidden }))
            .map_err(CancelError::from)
    }
}

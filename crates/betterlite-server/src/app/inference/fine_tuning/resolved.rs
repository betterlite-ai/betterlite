use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::routes::CallType::{
    self, AcancelFineTuningJob, AcreateFineTuningJob, AlistFineTuningJobs, AretrieveFineTuningJob,
};
use betterlite_error::error::class_message;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use serde_json::Number;

use crate::api::batch_create_route::answer::split_answer;
use crate::api::fine_tuning_cancel::ports::{
    CancelError, CancelJob, ResolvedModelExecutor as CancelPort,
};
use crate::api::fine_tuning_routes::ports::{
    ResolvedModelExecutor as TuningPort, TuningError, TuningJob,
};
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::state::ServerState;

// a raise that is no typed class reaches the route as Python's bare Exception
const EXCEPTION: &str = "Exception";

// llm_router's four fine-tuning calls, which the routes' unified-id and target-model branches send their data through
pub struct RouterTuning {
    calls: Arc<RouterCalls>,
}

// LiteLLM's load_config builds a Router for every config, an empty model_list included, so the routes get Some; None only when the calls fail to build, which server startup refuses first
pub fn executor(state: &Arc<ServerState>) -> Option<Arc<RouterTuning>> {
    match router_calls(state) {
        Ok(calls) => Some(Arc::new(RouterTuning {
            calls: Arc::new(calls),
        })),
        Err(error) => {
            tracing::error!(%error, "the fine-tuning router calls could not be built");
            None
        }
    }
}

// what the router raised, as the route's caught mapping reads it
struct Raised {
    class: &'static str,
    message: String,
    status: Option<u16>,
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
        let request = GenericRequest {
            call_type: String::from(name),
            args,
        };
        let outcome = Box::pin(self.calls.generic.generic_call(request)).await?;
        let GenericOutcome::Json(answer) = outcome else {
            return Err(Raised {
                class: EXCEPTION,
                message: format!("the router answered {name} without a JSON body"),
                status: None,
            });
        };
        split_answer(&answer).map_err(Raised::from)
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

// a typed class keeps its name, message and status, as the router re-raises the deployment's exception; anything else is a bare Exception
impl From<GenericError> for Raised {
    fn from(error: GenericError) -> Self {
        if let GenericError::Failed(failure) = &error
            && let FailureCause::Class(class)
            | FailureCause::Messages { class, .. }
            | FailureCause::Hop { class, .. } = &failure.cause
        {
            return Self {
                class: class_name(class),
                message: class_message(class),
                status: class_status(class),
            };
        }
        Self {
            class: EXCEPTION,
            message: error.to_string(),
            status: None,
        }
    }
}

impl From<ResponseRewriteError> for Raised {
    fn from(error: ResponseRewriteError) -> Self {
        Self {
            class: EXCEPTION,
            message: error.to_string(),
            status: None,
        }
    }
}

impl From<serde_json::Error> for Raised {
    fn from(error: serde_json::Error) -> Self {
        Self {
            class: EXCEPTION,
            message: error.to_string(),
            status: None,
        }
    }
}

impl From<Raised> for TuningError {
    fn from(raised: Raised) -> Self {
        Self::Raised {
            class: raised.class,
            message: raised.message,
            status: raised.status,
        }
    }
}

impl From<Raised> for CancelError {
    fn from(raised: Raised) -> Self {
        Self::Raised {
            class: raised.class,
            message: raised.message,
            status: raised.status,
        }
    }
}

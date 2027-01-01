pub(super) mod failure;

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::fine_tuning_read::{FineTuningReadInput, FineTuningReadOutcome};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::routes::CallType;
use betterlite_error::error::class_message;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::fine_tuning_dispatch::failure::TuningFailure;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use chrono::{DateTime, FixedOffset};
use serde::Deserialize;

use self::failure::ServiceFailure;
use super::services::TuningServices;
use crate::api::fine_tuning_cancel::ports::{cancel_call, caught as cancel_caught};
use crate::api::fine_tuning_routes::ports::{caught, create_call, list_call, retrieve_call};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::CallExecutors;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_completion::chat_target::record_attempt;
use crate::server::ServerError;
use crate::state::ServerState;

const HIDDEN_PARAMS: &str = "_hidden_params";
// the provider the fine-tuning functions default custom_llm_provider to
const OPENAI: &str = "openai";

#[derive(Clone, Copy)]
enum TuningCall {
    Create,
    Retrieve,
    List,
    Cancel,
}

impl TuningCall {
    const ALL: [Self; 4] = [Self::Create, Self::Retrieve, Self::List, Self::Cancel];

    const fn call_type(self) -> CallType {
        match self {
            Self::Create => CallType::AcreateFineTuningJob,
            Self::Retrieve => CallType::AretrieveFineTuningJob,
            Self::List => CallType::AlistFineTuningJobs,
            Self::Cancel => CallType::AcancelFineTuningJob,
        }
    }
}

// factory_function's fine-tuning entries: the picked deployment's merged arguments run the route's own call through the shared services
struct TuningExecutor {
    call: TuningCall,
    services: Arc<TuningServices>,
    metadata: Arc<AttemptMetadata>,
    failure: Arc<FailureExit>,
    clock: Arc<dyn WrapperClock>,
}

// acreate_fine_tuning_job, aretrieve_fine_tuning_job, alist_fine_tuning_jobs and acancel_fine_tuning_job over one TuningServices
pub(crate) fn executors(state: &Arc<ServerState>) -> Result<CallExecutors, RouterCallsError> {
    let metadata = Arc::new(router_metadata(state)?);
    let failure = Arc::new(
        FailureExit::for_server(state)
            .map_err(|error| RouterCallsError::Logging(Box::new(ServerError::from(error))))?,
    );
    let services = Arc::new(TuningServices::new(state));
    let clock: Arc<dyn WrapperClock> = Arc::new(SdkRuntime {
        start: Instant::now(),
    });
    let mut listed = Vec::new();
    for call in TuningCall::ALL {
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(TuningExecutor {
            call,
            services: Arc::clone(&services),
            metadata: Arc::clone(&metadata),
            failure: Arc::clone(&failure),
            clock: Arc::clone(&clock),
        });
        listed.push((String::from(<&str>::from(call.call_type())), executor));
    }
    Ok(listed)
}

#[async_trait]
impl GenericCallExecutor for TuningExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.clock.now();
        let provider =
            text_of(&request.args, "custom_llm_provider").unwrap_or_else(|| String::from(OPENAI));
        if let Some(handle) = &request.logging {
            record_attempt(handle, &request.args)
                .map_err(|error| GenericError::from(error.class))?;
        }
        let answer = match Box::pin(self.run(&request.args)).await {
            Ok(answer) => answer,
            Err(failure) => {
                let error = failure.generic(&provider);
                if let Some(handle) = &request.logging {
                    let report = self.failure_report(&error, start);
                    // The router's failure listener must finish before the retry selects another deployment.
                    Box::pin(self.failure.log_call(&handle.state, report)).await;
                }
                return Err(error);
            }
        };
        let mut body = with_hidden_params(answer, &request.args);
        let model = text_of(&request.args, "model");
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: <&str>::from(self.call.call_type()),
            model: model.as_deref(),
            request: &request.args,
            times: CallTimes {
                start,
                end: self.clock.now(),
            },
            answer: None,
        };
        update_answer(self.metadata.as_ref(), &mut body, update).await;
        Ok(GenericOutcome::Json(body))
    }
}

impl TuningExecutor {
    fn failure_report(&self, error: &GenericError, start: DateTime<FixedOffset>) -> FailureReport {
        let class = error.class();
        let exception = failure_facts(
            class_name(&class),
            class_message(&class),
            class_status(&class),
        );
        FailureReport {
            exception: Arc::new(exception),
            traceback: String::new(),
            start_time: Some(start),
            end_time: Some(self.clock.now()),
        }
    }

    // the route's own builder reads the merged arguments, then the matching service sends the call
    async fn run(&self, args: &RequestMap) -> Result<Json, ServiceFailure> {
        let data: JsonMap = transcode(args).map_err(ServiceFailure::Encode)?;
        match self.call {
            TuningCall::Create => {
                let call =
                    create_call(&data).map_err(|error| ServiceFailure::from(caught(&error)))?;
                let job = Box::pin(self.services.create_job(&call))
                    .await
                    .map_err(|error| ServiceFailure::Tuning(TuningFailure::Create(error)))?;
                transcode(&job).map_err(ServiceFailure::Encode)
            }
            TuningCall::Retrieve => {
                let call =
                    retrieve_call(&data).map_err(|error| ServiceFailure::from(caught(&error)))?;
                self.read(&FineTuningReadInput::ARetrieve(Box::new(call)))
                    .await
            }
            TuningCall::List => {
                let after = keyword(&data, "after")?;
                let limit = keyword(&data, "limit")?;
                let call = list_call(&data, after, limit)
                    .map_err(|error| ServiceFailure::from(caught(&error)))?;
                self.read(&FineTuningReadInput::AList(Box::new(call))).await
            }
            TuningCall::Cancel => {
                let call = cancel_call(&data)
                    .map_err(|error| ServiceFailure::from(cancel_caught(&error)))?;
                let job = Box::pin(self.services.cancel.run(&call))
                    .await
                    .map_err(|error| ServiceFailure::Tuning(TuningFailure::Cancel(error)))?;
                transcode(&job).map_err(ServiceFailure::Encode)
            }
        }
    }

    async fn read(&self, input: &FineTuningReadInput) -> Result<Json, ServiceFailure> {
        let outcome = Box::pin(self.services.read.run(input))
            .await
            .map_err(|error| ServiceFailure::Tuning(TuningFailure::Read(error)))?;
        match outcome {
            FineTuningReadOutcome::Page(page) => Ok(page.0),
            FineTuningReadOutcome::Job(job) => transcode(&job).map_err(ServiceFailure::Encode),
        }
    }
}

// These keywords sit beside the route's data. An invalid value must not silently turn into an unpaged request.
fn keyword<'data, Value>(
    data: &'data JsonMap,
    name: &'static str,
) -> Result<Option<Value>, ServiceFailure>
where
    Value: Deserialize<'data>,
{
    let Some(value) = data.get(name) else {
        return Ok(None);
    };
    Option::<Value>::deserialize(value).map_err(|source| ServiceFailure::Keyword { name, source })
}

// the job or page the SDK answered, with the picked deployment's model_id and api_base as its _hidden_params
fn with_hidden_params(mut answer: Json, args: &RequestMap) -> Json {
    let model_id = match args.get("model_info") {
        Some(Json::Object(info)) => text_of(info, "id"),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    let mut hidden = JsonObject::new();
    hidden.insert(
        String::from("model_id"),
        model_id.map_or(Json::Null, Json::Text),
    );
    let api_base = text_of(args, "api_base");
    hidden.insert(
        String::from("api_base"),
        api_base.map_or(Json::Null, Json::Text),
    );
    if let Json::Object(fields) = &mut answer {
        fields.insert(String::from(HIDDEN_PARAMS), Json::Object(hidden));
    }
    answer
}

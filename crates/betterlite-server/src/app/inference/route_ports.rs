pub(crate) mod responses;
pub(crate) mod router_rerank;
mod tests;
pub(crate) mod vector_store;

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::message::set_class_message;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use betterlite_tokenizer::count::runtime::runtime_counter;

use crate::api::rerank_routes::RerankRouter as _;
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::rerank_routes::handler::rerank_args;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_completion::RouterPortError;
use crate::app::inference::router_completion::assemble::attempt_mantle;
use crate::messages_call::MessagesCallError;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

const ARERANK: &str = "arerank";
const HIDDEN_PARAMS: &str = "_hidden_params";

// factory_function's arerank: the picked deployment's merged arguments run the call DirectRerank makes on the no-router branch
pub(crate) struct RerankExecutor {
    direct: DirectRerank,
    metadata: AttemptMetadata,
    clock: Arc<dyn WrapperClock>,
}

pub(crate) fn rerank_executor(
    state: &Arc<ServerState>,
) -> Result<(String, Arc<dyn GenericCallExecutor>), RouterCallsError> {
    let metadata = router_metadata(state)?;
    let direct = DirectRerank::from_server(state);
    let start = Instant::now();
    let clock = Arc::new(SdkRuntime { start });
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(RerankExecutor {
        direct,
        metadata,
        clock,
    });
    Ok((String::from(ARERANK), executor))
}

// the update_response_metadata step a router executor runs, over the server's cost service and its own token counter
pub(crate) fn router_metadata(
    state: &Arc<ServerState>,
) -> Result<AttemptMetadata, RouterCallsError> {
    let client = Arc::new(state.shared.client.clone());
    let snapshot = state.shared.model_cost.load();
    let counter = runtime_counter(&state.config, &client, &snapshot.catalog)
        .map_err(|source| RouterPortError::Counter(Box::new(source)))?;
    Ok(AttemptMetadata {
        service: state.cost_service.service.as_ref().ok().map(Arc::clone),
        counter: Arc::new(TokenizerCounter {
            counter: Arc::new(counter),
        }),
        detailed_timing: state.config.sections.detailed_timing.enabled,
        vertex: state.config.sections.vertex_credential_sources.clone(),
        mantle: attempt_mantle(state),
    })
}

#[async_trait]
impl GenericCallExecutor for RerankExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.clock.now();
        let args = rerank_args(&request.args)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let model = args.model.clone();
        let response = self.direct.arerank(args).await.map_err(|exception| {
            // LiteLLM's router re-raises the SDK's exception object, so its message rides on the class
            let mut class = exception.class;
            set_class_message(&mut class, exception.message);
            GenericError::from(class)
        })?;
        let mut body = answer_body(&response)?;
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: ARERANK,
            model: Some(model.as_str()),
            request: &request.args,
            times: CallTimes {
                start,
                end: self.clock.now(),
            },
            answer: None,
        };
        update_answer(&self.metadata, &mut body, update).await;
        Ok(GenericOutcome::Json(body))
    }
}

// the record as the provider code built it, its hidden params where update_answer lifts them out
fn answer_body(response: &RerankResponse) -> Result<Json, GenericError> {
    let mut fields: JsonObject = serde_json::to_value(response)
        .and_then(serde_json::from_value)
        .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
    let hidden: JsonObject = response.hidden_params.clone().into_iter().collect();
    fields.insert(String::from(HIDDEN_PARAMS), Json::Object(hidden));
    Ok(Json::Object(fields))
}

// LiteLLM raises PermissionDeniedError with an empty provider for a fully blocked model.
fn blocked_model(model: Option<&str>) -> ErrorClass {
    let message = MessagesCallError::Blocked.to_string();
    let details = ResponseDetails::for_provider(message, model.map(str::to_owned), "");
    ErrorClass::PermissionDenied(Box::new(details))
}

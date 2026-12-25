pub(crate) mod responses;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use betterlite_tokenizer::count::runtime::runtime_counter;
use serde_json::Number;

use crate::api::rerank_routes::RerankRouter;
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::rerank_routes::handler::rerank_args;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::RouterPortError;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

const ARERANK: &str = "arerank";
const HIDDEN_PARAMS: &str = "_hidden_params";

// route_request's arerank branch over the router's single calls, built once when the routes are; a failed build answers every call
pub(crate) struct RouterRerank {
    single: Result<Arc<RouterSingleCalls>, Arc<RouterCallsError>>,
}

pub(crate) fn rerank_router(state: &Arc<ServerState>) -> Arc<dyn RerankRouter> {
    let single = router_calls(state)
        .map(|calls| calls.single)
        .map_err(Arc::new);
    Arc::new(RouterRerank { single })
}

#[async_trait]
impl RerankRouter for RouterRerank {
    async fn arerank(&self, args: AsyncRerankArgs) -> Result<RerankResponse, RerankException> {
        let single = self
            .single
            .as_ref()
            .map_err(|error| plain_exception(&error.to_string()))?;
        let model = args.model.clone();
        let answer = single
            .async_call(&model, AsyncCall::Rerank, router_request(args))
            .await
            .map_err(|error| router_exception(&error))?;
        rerank_answer(answer)
    }
}

// Router.arerank(**data): the model goes on its own and every other key of data rides along as kwargs
fn router_request(args: AsyncRerankArgs) -> RequestMap {
    let mut request = RequestMap::new();
    request.insert(String::from("query"), Json::Text(args.query));
    let documents = args.documents.iter().map(RerankDocument::as_json).collect();
    request.insert(String::from("documents"), Json::List(documents));
    if let Some(provider) = args.custom_llm_provider {
        request.insert(String::from("custom_llm_provider"), Json::Text(provider));
    }
    if let Some(top_n) = args.top_n {
        request.insert(String::from("top_n"), Json::Number(Number::from(top_n)));
    }
    if let Some(fields) = args.rank_fields {
        let names = fields.into_iter().map(Json::Text).collect();
        request.insert(String::from("rank_fields"), Json::List(names));
    }
    if let Some(flag) = args.return_documents {
        request.insert(String::from("return_documents"), Json::Bool(flag));
    }
    if let Some(chunks) = args.max_chunks_per_doc {
        let count = Json::Number(Number::from(chunks));
        request.insert(String::from("max_chunks_per_doc"), count);
    }
    request.extend(args.kwargs);
    request
}

// what the router raised, with the class its cause carries; an unknown call type is a bare Exception
fn router_exception(error: &GenericError) -> RerankException {
    match error {
        GenericError::Failed(failure) => RerankException {
            class: failure.cause.class(),
            message: error.to_string(),
        },
        GenericError::UnknownCallType(_) => plain_exception(&error.to_string()),
    }
}

// the executor's body read back into the record the route answers, its hidden params kept for the route's headers
fn rerank_answer(answer: AsyncAnswer) -> Result<RerankResponse, RerankException> {
    let AsyncAnswer::Response(body) = answer else {
        return Err(plain_exception(
            "the router answered a rerank with a stream",
        ));
    };
    let Json::Object(mut fields) = *body else {
        return Err(plain_exception(
            "the router's rerank answer is not an object",
        ));
    };
    let hidden: BTreeMap<String, Json> = match fields.shift_remove(HIDDEN_PARAMS) {
        Some(Json::Object(params)) => params.into_iter().collect(),
        None => BTreeMap::new(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(plain_exception(
                "the router's rerank hidden params are not an object",
            ));
        }
    };
    let mut response: RerankResponse = serde_json::to_value(&fields)
        .and_then(serde_json::from_value)
        .map_err(|error| plain_exception(&error.to_string()))?;
    response.hidden_params = hidden;
    Ok(response)
}

fn plain_exception(message: &str) -> RerankException {
    RerankException {
        class: plain_error(message),
        message: message.to_owned(),
    }
}

// factory_function's arerank: the picked deployment's merged arguments run the call DirectRerank makes on the no-router branch
pub(crate) struct RerankExecutor {
    direct: DirectRerank,
    metadata: AttemptMetadata,
    clock: Arc<dyn WrapperClock>,
}

pub(crate) fn rerank_executor(
    state: &Arc<ServerState>,
) -> Result<(String, Arc<dyn GenericCallExecutor>), RouterCallsError> {
    let client = Arc::new(state.shared.client.clone());
    let counter = runtime_counter(&state.config, &client, &state.shared.bundled_catalog)
        .map_err(|source| RouterPortError::Counter(Box::new(source)))?;
    let metadata = AttemptMetadata {
        service: state.cost_service.service.as_ref().ok().map(Arc::clone),
        counter: Arc::new(TokenizerCounter {
            counter: Arc::new(counter),
        }),
        detailed_timing: state.config.sections.detailed_timing.enabled,
    };
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(RerankExecutor {
        direct: DirectRerank::from_server(state),
        metadata,
        clock: Arc::new(SdkRuntime {
            start: Instant::now(),
        }),
    });
    Ok((String::from(ARERANK), executor))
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
            class.set_message(exception.message);
            GenericError::from(class)
        })?;
        let mut body = answer_body(&response)?;
        // the rerank route builds no logging object, so the step reads the merged arguments instead
        let update = MetadataUpdate {
            logging: None,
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

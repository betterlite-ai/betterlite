use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_logging::analytics::python::repr;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope};
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use serde_json::Number;

use super::{ARERANK, HIDDEN_PARAMS};
use crate::api::rerank_routes::RerankRouter as _;
use crate::api::rerank_routes::RerankRouting;
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::rerank_routes::failure::RerankFailure;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::router_routing;
use crate::messages_call::outcome::MessagesRouting;
use crate::messages_call::plan::{
    MessagesRoute, MessagesRouteInput, plan_messages_route, route_input,
};
use crate::messages_call::{MessagesCallError, merge_overrides, team_model};
use crate::state::ServerState;

const SPECIFIC_DEPLOYMENT: &str = "specific_deployment";

// route_request's arerank branches over the router's single calls, built once when the routes are; a failed build answers every call
pub(crate) struct RouterRerank {
    calls: Result<RerankCalls, Arc<RouterCallsError>>,
    direct: DirectRerank,
}

// Router.arerank and the router facts route_request plans on; arerank is no generic call, so the facts' own route_call stays unused
struct RerankCalls {
    single: Arc<RouterSingleCalls>,
    routing: Arc<dyn MessagesRouting>,
}

pub(crate) fn rerank_router(state: &Arc<ServerState>) -> Arc<dyn RerankRouting> {
    let calls = router_calls(state)
        .map(|calls| RerankCalls {
            routing: router_routing(ARERANK, Arc::clone(&state.shared.router), calls.generic),
            single: calls.single,
        })
        .map_err(Arc::new);
    Arc::new(RouterRerank {
        calls,
        direct: DirectRerank::from_server(state),
    })
}

#[async_trait]
impl RerankRouting for RouterRerank {
    async fn route(
        &self,
        args: AsyncRerankArgs,
        is_proxy_admin: bool,
    ) -> Result<RerankResponse, RerankFailure> {
        let calls = self.calls.as_ref().map_err(RerankFailure::internal)?;
        let mut data: JsonMap = converted(router_request(args.clone())).map_err(class_failure)?;
        data.insert(String::from("model"), JsonValue::String(args.model.clone()));
        data.remove("enable_tag_filtering");
        let input = route_input(ARERANK, &data, is_proxy_admin, None);
        match plan_messages_route(&input, Some(calls.routing.as_ref())) {
            MessagesRoute::Router {
                specific_deployment,
            } => {
                if input.has_override.0 && !input.has_api_key_or_base.0 {
                    merge_overrides(&mut data);
                }
                routed(calls, data, &input, specific_deployment).await
            }
            MessagesRoute::Direct => self
                .direct
                .arerank(args)
                .await
                .map_err(RerankFailure::from_exception),
            MessagesRoute::Blocked => Err(blocked(&args.model)),
            // data["model"] raises KeyError('model'), which prints as the quoted key; a rerank body without a model never decodes this far
            MessagesRoute::MissingModel => Err(RerankFailure::internal("'model'")),
            // _route_user_config_request builds a Router per request, which only the container, pass-through and video routes have
            MessagesRoute::UserConfig => Err(RerankFailure::internal(
                "user_config is not supported on /rerank",
            )),
            // B4788 builds the agent registry; until then every a2a/ model is the absent agent LiteLLM answers not found for
            MessagesRoute::A2aAgent | MessagesRoute::NotFound => Err(not_found(&args.model)),
        }
    }
}

// Router.arerank(**data) on the plan's model: the team's own name for it, and the deployment name when the plan matched one
async fn routed(
    calls: &RerankCalls,
    mut data: JsonMap,
    input: &MessagesRouteInput,
    specific_deployment: bool,
) -> Result<RerankResponse, RerankFailure> {
    data.remove("model");
    let model = team_model(calls.routing.as_ref(), input)
        .or_else(|| input.model.clone())
        .unwrap_or_default();
    let mut request: RequestMap = converted(data).map_err(class_failure)?;
    if specific_deployment {
        // the single calls take the deployment name where route_request passes True for the model it names
        request.insert(String::from(SPECIFIC_DEPLOYMENT), Json::Text(model.clone()));
    }
    let answer = calls
        .single
        .async_call(&model, AsyncCall::Rerank, request, &AttemptScope::default())
        .await
        .map_err(|error| router_failure(&error))?;
    rerank_answer(answer)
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

// an exception that carries its class, which the route answers by the class's status, type and param
fn class_failure(class: ErrorClass) -> RerankFailure {
    RerankFailure::from_exception(RerankException {
        message: class_message(&class),
        class,
    })
}

// what the router raised, with the class its cause carries; an unknown call type is a bare Exception
fn router_failure(error: &GenericError) -> RerankFailure {
    match error {
        GenericError::Failed(failure) => RerankFailure::from_exception(RerankException {
            class: failure.cause.class(),
            message: error.to_string(),
        }),
        GenericError::UnknownCallType(_) => RerankFailure::internal(error),
    }
}

// _raise_if_model_fully_blocked raises PermissionDeniedError with an empty provider for the model
fn blocked(model: &str) -> RerankFailure {
    let message = MessagesCallError::Blocked.to_string();
    let details = ResponseDetails::for_provider(message, Some(model.to_owned()), "");
    class_failure(ErrorClass::PermissionDenied(Box::new(details)))
}

// ProxyModelNotFoundError is an HTTPException, so the route answers str(e): its status, then the detail dict's repr
fn not_found(model: &str) -> RerankFailure {
    let route = route_endpoint(ARERANK).unwrap_or(ARERANK);
    let error = ProxyModelNotFoundError::new(route, model, true);
    let status = ProxyModelNotFoundError::STATUS.as_u16();
    repr(&error.detail).map_or_else(
        |failure| RerankFailure::internal(&failure),
        |detail| RerankFailure::http_exception(status, &detail),
    )
}

// the executor's body read back into the record the route answers, its hidden params kept for the route's headers
fn rerank_answer(answer: AsyncAnswer) -> Result<RerankResponse, RerankFailure> {
    let AsyncAnswer::Response(body) = answer else {
        return Err(RerankFailure::internal(
            "the router answered a rerank with a stream",
        ));
    };
    let Json::Object(mut fields) = *body else {
        return Err(RerankFailure::internal(
            "the router's rerank answer is not an object",
        ));
    };
    let hidden: BTreeMap<String, Json> = match fields.shift_remove(HIDDEN_PARAMS) {
        Some(Json::Object(params)) => params.into_iter().collect(),
        None => BTreeMap::new(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(RerankFailure::internal(
                "the router's rerank hidden params are not an object",
            ));
        }
    };
    let mut response: RerankResponse = serde_json::to_value(&fields)
        .and_then(serde_json::from_value)
        .map_err(|error| RerankFailure::internal(&error))?;
    response.hidden_params = hidden;
    Ok(response)
}

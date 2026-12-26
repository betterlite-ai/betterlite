use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::StatusCode;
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
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use serde::Serialize;
use serde_json::Number;

use super::{ARERANK, HIDDEN_PARAMS};
use crate::api::rerank_routes::cached::cached_rerank;
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::rerank_routes::failure::RerankFailure;
use crate::api::rerank_routes::{RerankCache, RerankRouting};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::router_routing;
use crate::messages_call::outcome::MessagesRouting;
use crate::messages_call::plan::{
    MessagesRoute, MessagesRouteInput, plan_messages_route, route_input,
};
use crate::messages_call::steps::mock_params_disallowed;
use crate::messages_call::{MessagesCallError, merge_overrides, team_model};
use crate::route_read_through::ModelReadThrough;
use crate::state::ServerState;

const SPECIFIC_DEPLOYMENT: &str = "specific_deployment";

// route_request's arerank branches over the router's single calls, built once when the routes are; a failed build answers every call
pub(crate) struct RouterRerank {
    calls: Result<RerankCalls, Arc<RouterCallsError>>,
    direct: DirectRerank,
    // the client decorator around the litellm.arerank call route_request makes when no router branch takes the model
    cache: RerankCache,
    // model_registry_read_through, which route_request asks once for a model no branch takes
    read_through: Option<Arc<dyn ModelReadThrough>>,
    mock_allowed: bool,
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
        cache: RerankCache::new(state),
        read_through: state.model_read_through.read_through.clone(),
        mock_allowed: state.config.sections.mock_testing_params.allowed,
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
        mock_params_disallowed(&data, self.mock_allowed).map_err(|error| {
            // MockTestingParamsDisabledError is a 400 HTTPException whose detail holds the message under "error"
            let detail = BTreeMap::from([("error", error.to_string())]);
            http_detail(StatusCode::BAD_REQUEST.as_u16(), &detail)
        })?;
        data.remove("enable_tag_filtering");
        let input = route_input(ARERANK, &data, is_proxy_admin, None);
        if let Some(outcome) = self.attempt(calls, data.clone(), &input, &args).await {
            return outcome;
        }
        let Some(read_through) = self.read_through.as_deref() else {
            return Err(not_found(&args.model));
        };
        // the read-through may change the router's models, so the second attempt plans again
        if args.model.is_empty() || !read_through.attempt_model(&args.model).await {
            return Err(not_found(&args.model));
        }
        let retried = self.attempt(calls, data, &input, &args).await;
        retried.unwrap_or_else(|| Err(not_found(&args.model)))
    }
}

impl RouterRerank {
    // _route_request_single_attempt; None is the ProxyModelNotFoundError it raises when no branch takes the model
    async fn attempt(
        &self,
        calls: &RerankCalls,
        mut data: JsonMap,
        input: &MessagesRouteInput,
        args: &AsyncRerankArgs,
    ) -> Option<Result<RerankResponse, RerankFailure>> {
        let outcome = match plan_messages_route(input, Some(calls.routing.as_ref())) {
            MessagesRoute::Router {
                specific_deployment,
            } => {
                if input.has_override.0 && !input.has_api_key_or_base.0 {
                    merge_overrides(&mut data);
                }
                routed(calls, data, input, specific_deployment).await
            }
            MessagesRoute::Direct => {
                let attempt = self.cache.direct(&data, &args.model).await;
                cached_rerank(attempt, &self.direct, args.clone())
                    .await
                    .map_err(RerankFailure::from_exception)
            }
            MessagesRoute::Blocked => Err(blocked(&args.model)),
            // data["model"] raises KeyError('model'), which prints as the quoted key; a rerank body without a model never decodes this far
            MessagesRoute::MissingModel => Err(RerankFailure::internal("'model'")),
            // _route_user_config_request builds a Router per request, which only the container, pass-through and video routes have
            MessagesRoute::UserConfig => Err(RerankFailure::internal(
                "user_config is not supported on /rerank",
            )),
            // B4788 builds the agent registry; until then every a2a/ model is the absent agent LiteLLM falls through to not found for
            MessagesRoute::A2aAgent | MessagesRoute::NotFound => return None,
        };
        Some(outcome)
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
        .async_call(&model, AsyncCall::Rerank, request)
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

// ProxyModelNotFoundError, the 400 HTTPException route_request raises when no branch takes the model
fn not_found(model: &str) -> RerankFailure {
    let route = route_endpoint(ARERANK).unwrap_or(ARERANK);
    let error = ProxyModelNotFoundError::new(route, model, true);
    http_detail(ProxyModelNotFoundError::STATUS.as_u16(), &error.detail)
}

// an HTTPException the route answers as str(e): its status, then the repr of its detail dict
fn http_detail<Detail>(status: u16, detail: &Detail) -> RerankFailure
where
    Detail: Serialize,
{
    repr(detail).map_or_else(
        |failure| RerankFailure::internal(&failure),
        |text| RerankFailure::http_exception(status, &text),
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

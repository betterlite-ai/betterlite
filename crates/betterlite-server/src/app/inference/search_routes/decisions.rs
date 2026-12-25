mod dispatch;
mod failures;
mod hooks;
mod preparation;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_ops::decisions_routes::error::DecisionsRouteError;
use betterlite_server_ops::decisions_routes::routes::routes;
use betterlite_server_ops::decisions_routes::state::DecisionsRouteState;
use serde::Serialize;
use serde::de::DeserializeOwned;

use self::dispatch::RouterDecisions;
use self::failures::DecisionFailures;
use self::hooks::DecisionLogging;
use self::preparation::DecisionSetup;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::RouterCalls;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::state::ServerState;

// LiteLLM's proxy version, which the pre-call step, the success headers and the exception handler report
const VERSION: &str = env!("CARGO_PKG_VERSION");
const HIDDEN_PARAMS: &str = "_hidden_params";

// B8276's systemone and decisions paths over the pre-call step, route_request through RouterCalls, ProxyLogging's hooks and _handle_llm_api_exception
#[must_use]
pub fn decisions_router(state: &Arc<ServerState>, calls: &RouterCalls) -> Router {
    routes(DecisionsRouteState {
        preparation: Arc::new(DecisionSetup {
            step: pre_call_step(state),
        }),
        dispatch: Arc::new(RouterDecisions {
            router: Arc::clone(&state.shared.router),
            generic: Arc::clone(&calls.generic),
            decisions: Arc::clone(&calls.decisions),
        }),
        hooks: Arc::new(DecisionLogging {
            logging: Arc::clone(&state.shared.proxy_logging),
            tasks: state.shared.http.tracker.clone(),
        }),
        exception_handler: Arc::new(DecisionFailures {
            state: Arc::clone(state),
        }),
        timing: state.config.sections.detailed_timing,
    })
}

// One JSON shape into another through serde values; a shape that does not convert is a plain exception, so a 500
fn transcoded<Source, Target>(value: &Source) -> Result<Target, DecisionsRouteError>
where
    Source: Serialize + ?Sized,
    Target: DeserializeOwned,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            DecisionsRouteError::Pipeline(ProxyHookError::Other(format!(
                "the decisions data does not convert: {error}"
            )))
        })
}

// get_hidden_params_dict: the response's _hidden_params object, else none
fn hidden_params(response: &Json) -> Result<JsonMap, DecisionsRouteError> {
    let Json::Object(fields) = response else {
        return Ok(JsonMap::new());
    };
    match fields.get(HIDDEN_PARAMS) {
        Some(Json::Object(hidden)) => transcoded(hidden),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => Ok(JsonMap::new()),
    }
}

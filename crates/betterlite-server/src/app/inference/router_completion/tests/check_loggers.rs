use std::sync::Arc;

use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::Selection;

use super::{environment, install_router, json_request, state_from};
use crate::app::inference::router_completion::router_completion;
use crate::routing::prompt_affinity::tests::{event, payload};
use crate::state::ServerState;

// two deployments in one group, so a pin is what makes the pick land on the second
const DEPLOYMENTS: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n  - model_name: chat\n    model_info:\n      id: dep-two\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n";
const PROMPT_CACHING: &str = "PromptCachingDeploymentCheck";
const MODEL_RATE_LIMITS: &str = "ModelRateLimitingCheck";

fn checked_state(checks: &str) -> Arc<ServerState> {
    let source = format!("{DEPLOYMENTS}  optional_pre_call_checks: [{checks}]\n");
    state_from(&source, &environment())
}

// how often litellm.callbacks lists the class
pub(crate) fn listed(state: &ServerState, class_name: &str) -> usize {
    let registry = state.shared.callbacks.read().unwrap();
    let identities = registry.list_identities(CallbackList::Callbacks);
    identities
        .iter()
        .filter(|identity| identity.class_name == class_name)
        .count()
}

fn registered(state: &ServerState, class_name: &str) -> Arc<dyn CallbackLogger> {
    let loggers = state
        .shared
        .callbacks
        .read()
        .unwrap()
        .loggers(CallbackPhase::Success);
    loggers
        .into_iter()
        .find(|logger| logger.callback_name() == class_name)
        .unwrap()
}

// a system prompt past the 1024 token minimum, with the breakpoint the pin key is taken at
fn long_request() -> RequestMap {
    let system = "be brief ".repeat(1200);
    json_request(&format!(
        r#"{{"model":"chat","messages":[{{"role":"system","content":"{system}"}},{{"role":"user","content":"why is the sky blue","cache_control":{{"type":"ephemeral"}}}}]}}"#
    ))
}

// add_optional_pre_call_checks puts each check it builds into litellm.callbacks, and a later call answers the kept completion
#[tokio::test]
async fn check_loggers_list_each_configured_check_once() {
    let state = checked_state("prompt_caching, enforce_model_rate_limits");
    let _first = router_completion(&state).unwrap();
    let _second = router_completion(&state).unwrap();
    assert_eq!(listed(&state, PROMPT_CACHING), 1);
    assert_eq!(listed(&state, MODEL_RATE_LIMITS), 1);
}

#[tokio::test]
async fn check_loggers_list_nothing_without_the_checks() {
    let state = state_from(DEPLOYMENTS, &environment());
    let _completion = router_completion(&state).unwrap();
    assert_eq!(listed(&state, PROMPT_CACHING), 0);
    assert_eq!(listed(&state, MODEL_RATE_LIMITS), 0);
}

// PromptCachingDeploymentCheck.async_log_success_event pins the deployment that served the prompt, and the next pick over the group reads the pin
#[tokio::test]
async fn check_loggers_pin_the_deployment_that_served_a_long_prompt() {
    let state = checked_state("prompt_caching");
    assert!(install_router(&state, false));
    let completion = router_completion(&state).unwrap().completion;
    assert_eq!(listed(&state, MODEL_RATE_LIMITS), 0);
    let request = long_request();
    let messages = request.get("messages").cloned().unwrap();
    let mut served = payload();
    served.call_type = "acompletion".to_owned();
    served.model = "gpt-4o-mini".to_owned();
    served.model_id = Some("dep-two".to_owned());
    served.messages = Some(messages.clone());
    registered(&state, PROMPT_CACHING)
        .async_log_success_event(event(served))
        .await
        .unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = completion.parts.routing.select(&selection).await.unwrap();
    assert_eq!(
        picked.model_info.get("id"),
        Some(&Json::Text("dep-two".to_owned()))
    );
}

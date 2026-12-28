use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_sdk::router_completion::types::Selection;

use super::{chat_request, environment, install_router, state_from};
use crate::app::inference::router_completion::router_completion;
use crate::state::ServerState;

// one deployment that allows no request a minute, so ModelRateLimitingCheck refuses it whenever the router runs the check
const RATE_LIMITED: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      rpm: 0\nrouter_settings:\n  routing_strategy: simple-shuffle\n  disable_cooldowns: true\n";

// update_settings(optional_pre_call_checks=...) as the database sync publishes it to the running router
pub(crate) fn apply_checks(state: &Arc<ServerState>, checks: &[&str]) {
    let values = BTreeMap::from([(
        String::from("optional_pre_call_checks"),
        JsonValue::from(checks.to_vec()),
    )]);
    let applied = AppliedSettings::from_values(&values).unwrap();
    *state.shared.router.get().unwrap().applied.write().unwrap() = Arc::new(applied);
}

// set_optional_pre_call_checks adds ModelRateLimitingCheck to the running router and a later list removes it, so the next deployment check follows each list
#[tokio::test]
async fn applied_checks_turn_the_rate_limit_check_on_and_off_for_the_selection() {
    let state = state_from(RATE_LIMITED, &environment());
    assert!(install_router(&state, false));
    let completion = router_completion(&state).unwrap().completion;
    let request = chat_request();
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let routing = &completion.parts.routing;
    let picked = routing
        .select(&selection)
        .await
        .expect("the config names no check that limits the pick");
    assert_eq!(
        picked.model_info.get("id"),
        Some(&Json::Text(String::from("dep-one")))
    );
    routing.check(&picked, &request).await.unwrap();
    apply_checks(&state, &["enforce_model_rate_limits"]);
    let limited = routing.select(&selection).await.unwrap();
    let refused = routing
        .check(&limited, &request)
        .await
        .expect_err("the applied list turns the rpm check on");
    assert!(matches!(refused.class, ErrorClass::RateLimit(_)));
    apply_checks(&state, &["prompt_caching"]);
    let allowed = routing.select(&selection).await.unwrap();
    routing
        .check(&allowed, &request)
        .await
        .expect("a list leaving enforce_model_rate_limits out drops the check");
}

// a null list returns before anything changes, so the check the last list enabled keeps refusing
#[tokio::test]
async fn applied_checks_keep_the_last_list_through_a_null() {
    let state = state_from(RATE_LIMITED, &environment());
    assert!(install_router(&state, false));
    let completion = router_completion(&state).unwrap().completion;
    let request = chat_request();
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    apply_checks(&state, &["enforce_model_rate_limits"]);
    let routing = &completion.parts.routing;
    let limited = routing.select(&selection).await.unwrap();
    let first = routing.check(&limited, &request).await.unwrap_err();
    assert!(matches!(first.class, ErrorClass::RateLimit(_)));
    *state.shared.router.get().unwrap().applied.write().unwrap() =
        Arc::new(AppliedSettings::default());
    let retained = routing.select(&selection).await.unwrap();
    let second = routing.check(&retained, &request).await.unwrap_err();
    assert!(matches!(second.class, ErrorClass::RateLimit(_)));
}

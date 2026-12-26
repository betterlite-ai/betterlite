#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::decisions::Json;
use betterlite_server_inference::auto_router_preview::RoutingAnswer;
use betterlite_server_inference::router_preview_validation::MAX_BYTES;
use futures_util::stream;
use rstest::rstest;
use tokio::time;
use tower::ServiceExt as _;

use super::{TEST_ROUTING, routes};
use crate::auth_context::testing::master_caller;
use crate::routes::tests::state_for;
use crate::routing::strategy_registration::start;
use crate::state::ServerState;

const CONFIG: &str = r#"{"general_settings": {"master_key": "sk-test"}, "model_list": [
  {"model_name": "small", "litellm_params": {"model": "openai/gpt-4o-mini", "api_key": "sk-fake"}},
  {"model_name": "middle", "litellm_params": {"model": "openai/gpt-4o", "api_key": "sk-fake"}},
  {"model_name": "saved-router", "litellm_params": {"model": "auto_router/complexity_router",
   "complexity_router_config": {"tiers": {"SIMPLE": "middle", "MEDIUM": "small"}}}, "model_info": {"id": "saved"}},
  {"model_name": "plain", "litellm_params": {"model": "openai/gpt-4o", "api_key": "sk-fake"}, "model_info": {"id": "plain"}}]}"#;

const TIERS: &str =
    r#""complexity_router_config": {"tiers": {"SIMPLE": "small", "MEDIUM": "middle"}}"#;

// the body up to it is stretched to exactly MAX_BYTES, so a byte after it is the first one past the bound
const PADDING: &str = "PADDING";

// a body that never arrives
const STALLED: &str = "STALLED";

// the proxy as startup leaves it: the router installed from the config and the strategies registered
async fn served(installed: bool) -> Arc<ServerState> {
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load(CONFIG).unwrap();
    let state = state_for(&config);
    if installed {
        let construction = RouterConstruction::default();
        state
            .shared
            .router
            .install_from_config(&state.config, false, construction)
            .unwrap();
        start(&state).await.unwrap();
    }
    state
}

async fn post(state: &Arc<ServerState>, body: Body) -> (u16, String) {
    let request = Request::post(TEST_ROUTING)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(master_caller())
        .body(body)
        .unwrap();
    let response = routes(state).oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

// the decision a live turn would log, for the body's router or the saved one, and never a call to the routed model
#[rstest]
#[case::prompt(r#"{"prompt": "hello", TIERS}"#, "small", "auto_router_routing_test")]
#[case::messages(
    r#"{"messages": [{"role": "user", "content": "hello"}], TIERS}"#,
    "small",
    "auto_router_routing_test"
)]
#[case::named_router(
    r#"{"prompt": "hello", "router_name": "form", TIERS}"#,
    "small",
    "form"
)]
#[case::saved_router(
    r#"{"prompt": "hello", "saved_model_id": "saved", TIERS}"#,
    "middle",
    "saved-router"
)]
// get_model_for_tier's fallbacks when the classified tier has no model: default_model first, then MEDIUM
#[case::default_model_fallback(
    r#"{"prompt": "hello", "default_model": "middle", "complexity_router_config": {"tiers": {"MEDIUM": "small"}}}"#,
    "middle",
    "auto_router_routing_test"
)]
#[case::medium_fallback(
    r#"{"prompt": "hello", "complexity_router_config": {"tiers": {"MEDIUM": "middle"}}}"#,
    "middle",
    "auto_router_routing_test"
)]
#[tokio::test]
async fn auto_router_preview_behaviors(
    #[case] body: &str,
    #[case] model: &str,
    #[case] router: &str,
) {
    let state = served(true).await;
    let (status, text) = post(&state, Body::from(body.replace("TIERS", TIERS))).await;
    assert_eq!(status, 200, "{text}");
    let answer: RoutingAnswer = serde_json::from_str(&text).unwrap();
    assert_eq!(answer.routed_model, model);
    assert!(answer.routed_model_configured);
    let decision = &answer.routing_decision;
    let named = |value: &str| Some(Json::Text(value.to_owned()));
    assert_eq!(decision.get("router_model_name").cloned(), named(router));
    assert_eq!(decision.get("router_type").cloned(), named("complexity"));
    assert_eq!(decision.get("routed_model").cloned(), named(model));
}

// the validators' 422s, the saved router's 404 and 400, the plugin refusals, the byte bound, the timeout and the missing router
#[rstest]
#[case::both_carriers(
    r#"{"prompt": "hi", "messages": [{"role": "user", "content": "hi"}], TIERS}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Value error, provide exactly one of prompt or messages"}]}"#
)]
#[case::no_carrier(
    r#"{"complexity_router_config": {"tiers": {"SIMPLE": "small"}}}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Value error, provide exactly one of prompt or messages"}]}"#
)]
#[case::blank_prompt(
    r#"{"prompt": " ", TIERS}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Value error, prompt must not be blank"}]}"#
)]
#[case::empty_messages(
    r#"{"messages": [], TIERS}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Value error, messages must not be empty"}]}"#
)]
#[case::blank_role(
    r#"{"messages": [{"role": "user", "content": "hi"}, {"role": " "}], TIERS}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body","messages"],"msg":"Value error, messages[1] needs a non-empty string role"}]}"#
)]
#[case::numeric_content(
    r#"{"messages": [{"role": "user", "content": 3}], TIERS}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body","messages"],"msg":"Value error, messages[0] content must be a string, a list of blocks, or null"}]}"#
)]
#[case::empty_saved_id(
    r#"{"prompt": "hi", "saved_model_id": "", TIERS}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body","saved_model_id"],"msg":"String should have at least 1 character"}]}"#
)]
#[case::unknown_saved(
    r#"{"prompt": "hi", "saved_model_id": "missing", TIERS}"#,
    true,
    404,
    r#"{"detail":"Saved auto router is unavailable"}"#
)]
#[case::saved_plain_model(
    r#"{"prompt": "hi", "saved_model_id": "plain", TIERS}"#,
    true,
    400,
    r#"{"detail":"Saved deployment is not a complexity auto router"}"#
)]
#[case::scalar_system(
    r#"{"prompt": "hi", "system": true, TIERS}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body","system"],"msg":"Input should be a valid string"}]}"#
)]
#[case::text_in_system_blocks(
    r#"{"prompt": "hi", "system": [{"type": "text", "text": "be brief"}, "be brief"], TIERS}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body","system"],"msg":"Input should be a valid string"}]}"#
)]
#[case::plugins(
    r#"{"prompt": "hi", "complexity_router_config": {"plugins": ["budget"]}}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body","complexity_router_config","plugins"],"msg":"Input should be None"}]}"#
)]
#[case::classifier_plugin(
    r#"{"prompt": "hi", "complexity_router_config": {"classifier_plugin": "judge"}}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body","complexity_router_config","classifier_plugin"],"msg":"Input should be None"}]}"#
)]
// the body's plugins are refused while it parses, before the saved router's config replaces them
#[case::saved_with_plugins(
    r#"{"prompt": "hi", "saved_model_id": "saved", "complexity_router_config": {"plugins": []}}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body","complexity_router_config","plugins"],"msg":"Input should be None"}]}"#
)]
#[case::cache_aware(
    r#"{"prompt": "hi", "complexity_router_config": {"tiers": {"SIMPLE": "small"}, "cache_aware_routing": true}}"#,
    true,
    400,
    r#"{"detail":{"error":"Could not route this prompt: cache_aware_routing has no cached-model chooser on this proxy yet"}}"#
)]
#[case::no_router(
    r#"{"prompt": "hi", TIERS}"#,
    false,
    500,
    r#"{"detail":{"error":"No models configured on proxy"}}"#
)]
#[case::at_byte_bound(
    r#"{"prompt": " ", TIERS}PADDING"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Value error, prompt must not be blank"}]}"#
)]
#[case::past_byte_bound(
    r#"{"prompt": "hi", TIERS}PADDING "#,
    true,
    422,
    r#"{"detail":"request exceeds 1 MiB"}"#
)]
#[case::cancelled(
    "STALLED",
    false,
    408,
    r#"{"error":{"message":"request timed out","type":"invalid_request_error","param":null,"code":"408"}}"#
)]
#[tokio::test]
async fn auto_router_preview_boundaries(
    #[case] body: &str,
    #[case] installed: bool,
    #[case] status: u16,
    #[case] expected: &str,
) {
    let state = served(installed).await;
    let text = body.replace("TIERS", TIERS);
    let fill = text
        .find(PADDING)
        .map_or(0, |start| MAX_BYTES.saturating_sub(start));
    let sized = text.replace(PADDING, &" ".repeat(fill));
    let request = if sized == STALLED {
        // the route's 30 s timeout cancels the request, which paused time reaches at once
        time::pause();
        Body::from_stream(stream::pending::<Result<Bytes, Infallible>>())
    } else {
        Body::from(sized)
    };
    let answer = post(&state, request).await;
    assert_eq!(answer, (status, expected.to_owned()));
}

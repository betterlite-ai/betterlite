#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::decisions::Json;
use betterlite_server_inference::auto_router_preview::RoutingAnswer;
use rstest::rstest;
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

async fn post(state: &Arc<ServerState>, body: String) -> (u16, String) {
    let request = Request::post(TEST_ROUTING)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(master_caller())
        .body(Body::from(body))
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
#[tokio::test]
async fn auto_router_preview_behaviors(
    #[case] body: &str,
    #[case] model: &str,
    #[case] router: &str,
) {
    let state = served(true).await;
    let (status, text) = post(&state, body.replace("TIERS", TIERS)).await;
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

// the validators' 422s, the saved router's 404 and 400, the plugin refusal, the byte bound and the missing router
#[rstest]
#[case::both_carriers(
    r#"{"prompt": "hi", "messages": [{"role": "user", "content": "hi"}], TIERS}"#,
    true,
    422,
    r#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Value error, provide exactly one of prompt or messages"}]}"#
)]
#[case::no_carrier(
    r#"{TIERS}"#,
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
#[case::plugins(
    r#"{"prompt": "hi", "complexity_router_config": {"plugins": ["budget"]}}"#,
    true,
    422,
    r#"{"detail":"plugins is not settable over HTTP"}"#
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
#[tokio::test]
async fn auto_router_preview_boundaries(
    #[case] body: &str,
    #[case] installed: bool,
    #[case] status: u16,
    #[case] expected: &str,
) {
    let state = served(installed).await;
    let answer = post(&state, body.replace("TIERS", TIERS)).await;
    assert_eq!(answer, (status, expected.to_owned()));
}

// a body one byte past 1 MiB stops before decoding
#[tokio::test]
async fn auto_router_preview_boundaries_byte_bound() {
    let state = served(true).await;
    let body = format!("{{\"prompt\": \"hi\", {TIERS}}}{}", " ".repeat(0x0010_0000));
    let answer = post(&state, body).await;
    let expected = r#"{"detail":"request exceeds 1 MiB"}"#.to_owned();
    assert_eq!(answer, (422, expected));
}

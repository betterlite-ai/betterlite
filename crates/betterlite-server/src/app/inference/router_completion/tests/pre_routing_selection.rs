use std::net::SocketAddr;
use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_error::envelope::WireField;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::cooldown_policy::failed_call::requested_model_group;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use serde_json::Number;

use super::{
    ANSWER_JSON, environment, hidden_model_id, json_request, object_fields, response_body,
    response_hidden, router_completion, state_from,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::routing::strategy_registration::start;
use crate::state::ServerState;

const JSON_TYPE: (&str, &str) = ("content-type", "application/json");
const FAILED: &str = r#"{"error":{"message":"upstream broke","type":"server_error"}}"#;
const COMPACTED: &str = r#"{"id":"msg_summary","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"compaction","signature":"sig","content":"the summary"}],"stop_reason":"compaction","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
const NOWHERE: &str = "127.0.0.1:9";

// an auto-router marker over two tiers, the simple one pinning its output ceiling, and a member-only marker beside it
fn config(upstream: &str, settings: &str) -> String {
    format!(
        "model_list:
  - model_name: smart
    model_info: {{id: smart-id}}
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers:
          SIMPLE: [{{model_name: fast, litellm_params: {{max_tokens: 64}}}}]
          MEDIUM: [{{model_name: fast, litellm_params: {{max_tokens: 64}}}}]
          COMPLEX: [{{model_name: fast, litellm_params: {{max_tokens: 64}}}}]
          REASONING: strong
        context_compaction: {{model: compactor, trigger_ratio: 0.5, max_tokens: 512}}
  - model_name: member
    model_info: {{id: member-id}}
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers: {{SIMPLE: fast, MEDIUM: strong}}
  - model_name: fast
    model_info: {{id: fast-id}}
    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{upstream}/v1', api_key: sk-test}}
  - model_name: strong
    model_info: {{id: strong-id}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{upstream}/v1', api_key: sk-test}}
  - model_name: backup
    model_info: {{id: backup-id}}
    litellm_params: {{model: openai/gpt-4.1, api_base: 'http://{upstream}/v1', api_key: sk-test}}
  - model_name: compactor
    model_info: {{id: compactor-id}}
    litellm_params: {{model: anthropic/claude-sonnet-4-6, api_base: 'http://{upstream}/v1', api_key: sk-test}}
router_settings:
  routing_strategy: simple-shuffle
{settings}"
    )
}

// the booted proxy's state: the router from the config, the fast tier's small window, then the strategy registration over it
async fn tiered(upstream: &str, settings: &str) -> Arc<ServerState> {
    let state = state_from(&config(upstream, settings), &environment());
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    // betterlite-config declares no model_info token-limit or member keys, so the test hands the rows their values here
    for entry in &mut parts.entries {
        if matches!(entry.model_name.as_str(), "smart" | "fast") {
            entry.model_info.insert(
                String::from("max_input_tokens"),
                Json::Number(Number::from(1_200_u32)),
            );
            entry.model_info.insert(
                String::from("max_output_tokens"),
                Json::Number(Number::from(200_u32)),
            );
        }
        if entry.model_name == "member" {
            entry
                .model_info
                .insert(String::from("member_auto_router"), Json::Bool(true));
            entry
                .model_info
                .insert(String::from("team_id"), Json::Text(String::from("team-a")));
        }
    }
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    start(&state).await.unwrap();
    state
}

// the last attempt's metadata on the call's logging object, with the model group x-litellm-model-group reads from it
fn logged(handle: &LoggingHandle) -> (Option<String>, JsonObject) {
    let state = handle.state.lock().unwrap();
    let group = requested_model_group(&state.litellm_params);
    (
        group,
        object_fields(&state.litellm_params["metadata"]).clone(),
    )
}

fn answers(replies: &[(&str, &str)]) -> Vec<Vec<u8>> {
    replies
        .iter()
        .map(|(status, body)| reply(status, &[JSON_TYPE], body))
        .collect()
}

#[tokio::test]
async fn pre_routing_sends_the_call_to_the_tier_with_its_pinned_params() {
    let upstream = serve_each(answers(&[("200 OK", ANSWER_JSON)])).unwrap();
    let state = tiered(&upstream.address.to_string(), "").await;
    let completion = router_completion(&state).unwrap().completion;
    let request = json_request(
        r#"{"model":"smart","messages":[{"role":"user","content":"hello"}],"max_tokens":500,"metadata":{}}"#,
    );
    let handle = logging(0.0_f64);
    let answer = completion.acompletion(request, Some(&handle), None).await;
    let body = response_body(answer.unwrap());
    // x-litellm-model-id and x-litellm-model-name carry the tier, x-litellm-model-group the marker the caller asked for
    assert_eq!(hidden_model_id(&body), Some("fast-id"));
    assert_eq!(
        response_hidden(&body).get("litellm_model_name"),
        Some(&Json::Text(String::from("openai/gpt-4o-mini")))
    );
    let (group, metadata) = logged(&handle);
    assert_eq!(group.as_deref(), Some("smart"));
    assert_eq!(
        metadata.get("pre_routing_selected_model"),
        Some(&Json::Text(String::from("fast")))
    );
    let decision = object_fields(&metadata["routing_decision"]);
    assert_eq!(
        decision.get("router_type"),
        Some(&Json::Text(String::from("complexity")))
    );
    let calls = upstream.finish().unwrap();
    let [call] = calls.as_slice() else {
        panic!("the tier should be called once");
    };
    assert!(call.line.contains("/v1/chat/completions"), "{}", call.line);
    let provider = json_request(&call.body);
    assert_eq!(
        provider.get("model"),
        Some(&Json::Text(String::from("gpt-4o-mini")))
    );
    assert_eq!(
        provider.get("max_tokens"),
        Some(&Json::Number(Number::from(64_u32)))
    );
}

#[tokio::test]
async fn pre_routing_without_an_answer_keeps_the_group_and_restores_the_callers_ceiling() {
    let upstream = serve_each(answers(&[("200 OK", ANSWER_JSON)])).unwrap();
    let state = tiered(&upstream.address.to_string(), "").await;
    let completion = router_completion(&state).unwrap().completion;
    let request = json_request(
        r#"{"model":"strong","messages":[{"role":"user","content":"hi"}],"max_tokens":64,"metadata":{"_client_output_ceiling":{"max_tokens":500},"routing_decision":{"router_type":"complexity"}}}"#,
    );
    let handle = logging(0.0_f64);
    let answer = completion.acompletion(request, Some(&handle), None).await;
    let body = response_body(answer.unwrap());
    assert_eq!(hidden_model_id(&body), Some("strong-id"));
    // the hook's unrouted answer clears a decision no strategy made for this call
    let (group, metadata) = logged(&handle);
    assert_eq!(group.as_deref(), Some("strong"));
    assert_eq!(metadata.get("routing_decision"), None);
    assert_eq!(metadata.get("pre_routing_selected_model"), None);
    let calls = upstream.finish().unwrap();
    let [call] = calls.as_slice() else {
        panic!("the plain group should be called once");
    };
    let provider = json_request(&call.body);
    assert_eq!(
        provider.get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    assert_eq!(
        provider.get("max_tokens"),
        Some(&Json::Number(Number::from(500_u32)))
    );
}

// the messages one provider call carried
fn turns(request: &RequestMap) -> Vec<Json> {
    let Some(Json::List(messages)) = request.get("messages") else {
        panic!("the provider call carries no messages");
    };
    messages.clone()
}

#[tokio::test]
async fn pre_routing_arms_once() {
    let upstream = serve_each(answers(&[
        ("200 OK", COMPACTED),
        ("500 Internal Server Error", FAILED),
        ("200 OK", ANSWER_JSON),
    ]))
    .unwrap();
    let state = tiered(&upstream.address.to_string(), "  num_retries: 1\n").await;
    let completion = router_completion(&state).unwrap().completion;
    // four turns of about 400 tokens each against the tier's 1200 * 0.5 - 64 token budget
    let filler = "alpha ".repeat(400);
    let request = json_request(&format!(
        r#"{{"model":"smart","metadata":{{}},"messages":[{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"latest question"}}]}}"#
    ));
    let handle = logging(0.0_f64);
    let answer = completion.acompletion(request, Some(&handle), None).await;
    let body = response_body(answer.unwrap());
    assert_eq!(
        object_fields(&body).get("id"),
        Some(&Json::Text(String::from("answer")))
    );
    // the retry's own selection writes one decision in place of the first attempt's
    let (_, metadata) = logged(&handle);
    let decision = object_fields(&metadata["routing_decision"]);
    assert_eq!(
        decision.get("router_type"),
        Some(&Json::Text(String::from("complexity")))
    );
    let calls = upstream.finish().unwrap();
    let [compactor, first, retry] = calls.as_slice() else {
        panic!("the upstream should see one compactor call and two tier calls");
    };
    assert!(
        compactor.line.contains("/v1/messages"),
        "{}",
        compactor.line
    );
    assert!(compactor.body.contains("alpha alpha"), "{}", compactor.body);
    assert!(
        first.line.contains("/v1/chat/completions"),
        "{}",
        first.line
    );
    assert!(first.body.contains("the summary"), "{}", first.body);
    assert!(first.body.contains("latest question"), "{}", first.body);
    assert!(!first.body.contains("alpha"), "{}", first.body);
    // the retry selects again and its arm finds the call already compacted, so it sends the same messages
    assert_eq!(
        turns(&json_request(&first.body)),
        turns(&json_request(&retry.body))
    );
    assert_eq!(
        json_request(&retry.body).get("model"),
        Some(&Json::Text(String::from("gpt-4o-mini")))
    );
}

#[tokio::test]
async fn pre_routing_rejection_reaches_the_caller() {
    let state = tiered(NOWHERE, "").await;
    let completion = router_completion(&state).unwrap().completion;
    let request = json_request(
        r#"{"model":"member","messages":[{"role":"user","content":"Refused."}],"metadata":{}}"#,
    );
    let Err(error) = completion.acompletion(request, None, None).await else {
        panic!("the member marker answered an anonymous caller");
    };
    assert!(
        matches!(error.class, ErrorClass::PermissionDenied(_)),
        "{:?}",
        error.class
    );
    let envelope = error.class.metadata();
    assert_eq!(envelope.status_code, 403);
    assert_eq!(envelope.error_type, WireField::Null);
    assert_eq!(envelope.param, WireField::Null);
    assert_eq!(envelope.code, "403");
    assert_eq!(error.failed_deployment_id, None);
}

// the failed tier's pick rides back to the walk, so the chain configured for the tier, not the marker, runs
#[tokio::test]
async fn pre_routing_fallback_follows_the_selected_tier() {
    let upstream = serve_each(answers(&[
        ("500 Internal Server Error", FAILED),
        ("200 OK", ANSWER_JSON),
    ]))
    .unwrap();
    let settings = "  num_retries: 0\n  fallbacks: [{fast: [backup]}]\n";
    let state = tiered(&upstream.address.to_string(), settings).await;
    let completion = router_completion(&state).unwrap().completion;
    let request = json_request(
        r#"{"model":"smart","messages":[{"role":"user","content":"hello"}],"metadata":{}}"#,
    );
    let body = response_body(completion.acompletion(request, None, None).await.unwrap());
    assert_eq!(hidden_model_id(&body), Some("backup-id"));
    let calls = upstream.finish().unwrap();
    let [tier, backup] = calls.as_slice() else {
        panic!("the upstream should see the tier call and the fallback");
    };
    assert_eq!(
        json_request(&tier.body).get("model"),
        Some(&Json::Text(String::from("gpt-4o-mini")))
    );
    assert_eq!(
        json_request(&backup.body).get("model"),
        Some(&Json::Text(String::from("gpt-4.1")))
    );
}

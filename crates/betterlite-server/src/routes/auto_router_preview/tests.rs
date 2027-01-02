#![cfg(test)]

#[path = "fixtures/accounting.rs"]
mod accounting;
#[path = "fixtures/http.rs"]
mod http;

use self::http::{ADMIN, LIMITED, LLM, LOCAL, register, send};
use crate::{
    routes::tests::{empty_config, state_for},
    routing::strategy_registration::strategy_snapshot,
    state::ServerState,
};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_server_inference::auto_router_preview::decision::DecisionError;
use betterlite_server_management::member_router_writes::body::object;
use rstest::rstest;
use std::sync::atomic::Ordering;

#[rstest]
#[case::heuristic(LOCAL, false, "small", 0, ADMIN)]
#[case::limited(LOCAL, false, "small", 0, LIMITED)]
#[case::classifier(LLM, false, "large", 1, ADMIN)]
#[case::throttled(LLM, false, "large", 1, r#"{"user_id":"owner","user_role":"proxy_admin","api_key":"hashed-key","max_budget":0,"rpm_limit":30,"metadata":{"throttle_on_budget_exceeded":true}}"#)]
#[case::fallback(LLM, true, "small", 1, ADMIN)]
#[tokio::test]
async fn auto_router_preview_behaviors(
    #[case] mode: &str,
    #[case] fail: bool,
    #[case] model: &str,
    #[case] calls: usize,
    #[case] actor: &str,
) {
    let state = state_for(&empty_config());
    let throttle = serde_json::from_str("0.5").unwrap();
    let overrides = &state.auth_key_validation.overrides;
    overrides.set("budget_exceeded_throttle_percentage", throttle);
    let judge = register(&state, fail).await;
    let config = format!(
        r#"{{{mode},"tiers":{{"SIMPLE":["small"],"MEDIUM":["small"],"COMPLEX":["large"],"REASONING":["large"]}}}}"#
    );
    let (status, result) = send(&state, actor, &config).await;
    assert_eq!(status, 200, "{result:?}");
    assert_eq!(result["routed_model"], Json::Text(model.to_owned()));
    let visible = Json::Bool(actor != LIMITED);
    assert_eq!(result["routed_model_configured"], visible);
    let decision = object(result.get("routing_decision")).unwrap();
    if model == "large" {
        assert_eq!(decision["tier"], Json::Text("COMPLEX".to_owned()));
    }
    assert!(!decision.contains_key("savings_baseline_model"));
    assert_eq!(judge.calls.load(Ordering::Relaxed), calls);
    let live = strategy_snapshot(&state).unwrap();
    assert!(live.complexity.entries.is_empty());
}

#[tokio::test]
async fn auto_router_preview_boundaries() {
    let state = state_for(&empty_config());
    let (empty_id, detail) = send(&state, ADMIN, r#"{},"saved_model_id":"""#).await;
    assert_eq!(empty_id, 422);
    let issue: Json = serde_json::from_str(r#"[{"type":"string_too_short","loc":["body","saved_model_id"],"msg":"String should have at least 1 character"}]"#).unwrap();
    assert_eq!(detail["detail"], issue);
    let user = r#"{"user_role":"internal_user"}"#;
    assert_eq!(send(&state, user, "{}").await.0, 403);
    let inline = r#"{"classifier_type":"llm"}"#;
    let saved = format!(r#"{inline},"saved_model_id":"missing""#);
    let (invalid, detail_body) = send(&state, user, inline).await;
    assert_eq!(invalid, 422);
    let expected_issue: Json = serde_json::from_str(r#"[{"type":"value_error","loc":["body","complexity_router_config"],"msg":"Invalid classifier settings"}]"#).unwrap();
    assert_eq!(detail_body["detail"], expected_issue);
    assert_eq!(send(&state, user, &saved).await, (invalid, detail_body));
    let (status, missing) = send(&state, ADMIN, "{}").await;
    assert_eq!(status, 500);
    assert!(object(missing.get("detail")).unwrap().contains_key("error"));
    let judge = register(&state, false).await;
    let exhausted = r#"{"user_role":"proxy_admin","api_key":"spent","max_budget":0}"#;
    let billable = format!(r#"{{{LLM},"tiers":{{"SIMPLE":"small"}}}}"#);
    let (status_denied, denied) = send(&state, exhausted, &billable).await;
    assert_eq!(status_denied, 400);
    assert!(denied.contains_key("error"));
    assert_eq!(judge.calls.load(Ordering::Relaxed), 0);
    let (bad, none) = send(&state, ADMIN, r#"{"tiers":{}}"#).await;
    assert_eq!(bad, 400);
    let expected = Json::Text(DecisionError::NoDecision.to_string());
    assert_eq!(object(none.get("detail")).unwrap()["error"], expected);
}

#[path = "fixtures/validation.rs"]
mod bad;
mod billing;
mod cancellation;
mod catalog;
mod inventory;
mod jev;
mod limits;
mod validation;

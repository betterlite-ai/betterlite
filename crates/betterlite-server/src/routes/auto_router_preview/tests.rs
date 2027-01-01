#![cfg(test)]

#[path = "fixtures/accounting.rs"]
mod accounting;
#[path = "fixtures/http.rs"]
mod http;

use self::http::{register, send};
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

const ADMIN: &str = r#"{"user_id":"owner","user_role":"proxy_admin","api_key":"hashed-key"}"#;
const LLM: &str = r#""classifier_type":"llm","classifier_llm_config":{"model":"judge"}"#;

const LOCAL: &str = r#""classifier_type":"heuristic""#;
const LIMITED: &str = r#"{"user_role":"proxy_admin","models":["large"]}"#;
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

mod cancellation {
    use super::accounting::interrupted;
    #[tokio::test]
    async fn auto_router_preview_boundaries() {
        let (settled, later, bytes) = Box::pin(interrupted()).await;
        assert!(bytes < 1_048_576);
        assert!(!later);
        assert!(settled.key_list_transactions.is_empty());
        assert!(settled.team_list_transactions.is_empty());
    }
}

#[path = "fixtures/validation.rs"]
mod bad;
mod validation {
    use super::bad;
    use super::{Json, empty_config, rstest, send, state_for};
    #[rstest]
    #[case::ttl(bad::TTL)]
    #[case::minimum(bad::LOW)]
    #[case::maximum(bad::HIGH)]
    #[case::cooldown(bad::COOLDOWN)]
    #[case::keyword(bad::KEYWORD)]
    #[tokio::test]
    async fn auto_router_preview_boundaries(#[case] input: bad::Case) {
        let (config, kind, path) = input;
        let state = state_for(&empty_config());
        let user = r#"{"user_role":"internal_user"}"#;
        let (status, body) = send(&state, user, config).await;
        assert_eq!(status, 422);
        let Json::List(issues) = &body["detail"] else {
            panic!("expected validation issues")
        };
        let issue = super::object(issues.first()).unwrap();
        let loc = format!(r#"["body","complexity_router_config",{path}]"#);
        assert_eq!(issue["loc"], serde_json::from_str::<Json>(&loc).unwrap());
        assert_eq!(issue["type"], Json::Text(kind.to_owned()));
        let saved = format!(r#"{config},"saved_model_id":"missing""#);
        assert_eq!(send(&state, user, &saved).await, (status, body));
    }
}

mod billing {
    use super::{
        Json,
        accounting::{CLASSIFY, EMBED, KEY, Scenario, member},
        object, rstest,
    };
    use betterlite_http_fixture::error::FixtureError;
    use rust_decimal::Decimal;
    #[rstest]
    #[case::classifier(CLASSIFY, 110, 1)]
    #[case::query(EMBED, 100, 3)]
    #[tokio::test]
    async fn auto_router_preview_behaviors(
        #[case] mode: &str,
        #[case] micros: i64,
        #[case] calls: usize,
    ) {
        let result = Box::pin(member(mode, Scenario::Allowed)).await;
        assert_eq!(result.status, 200, "{:?}", result.body);
        assert_eq!(result.body["routed_model"], Json::Text("large".to_owned()));
        let requests = result.traffic.unwrap();
        assert_eq!(requests.len(), calls);
        if mode == EMBED {
            assert!(requests.last().unwrap().body.contains("what is 2+2"));
        }
        let cost = Decimal::new(micros, 6);
        let keys = result.spend.key_list_transactions;
        assert_eq!(keys.len(), 1);
        assert!(!keys.contains_key("unrelated"));
        assert_eq!(keys[KEY].0, cost);
        assert_eq!(result.spend.team_list_transactions["t"].0, cost);
    }
    #[tokio::test]
    async fn auto_router_preview_boundaries() {
        let denied = Box::pin(member(CLASSIFY, Scenario::Exhausted)).await;
        assert_eq!(denied.status, 422, "{:?}", denied.body);
        assert_eq!(
            object(denied.body.get("error")).unwrap()["type"],
            Json::Text("budget_exceeded".to_owned())
        );
        assert!(matches!(denied.traffic, Err(FixtureError::NoRequest)));
        assert!(denied.spend.key_list_transactions.is_empty());
    }
    mod fallback {
        use super::{EMBED, Json, Scenario, member};
        #[tokio::test]
        async fn auto_router_preview_behaviors() {
            let result = Box::pin(member(EMBED, Scenario::QueryFailure)).await;
            assert_eq!(result.status, 200);
            assert_eq!(result.body["routed_model"], Json::Text("small".to_owned()));
            let requests = result.traffic.unwrap();
            assert_eq!(requests.len(), 3);
            assert!(requests.last().unwrap().body.contains("what is 2+2"));
        }
    }
}

mod catalog {
    use super::{Json, http};
    use rust_decimal::Decimal;
    #[tokio::test]
    async fn auto_router_preview_behaviors() {
        let model = http::adaptive().await;
        assert_eq!(model.model_name, "live");
        assert_eq!(model.params_cost, Some(Decimal::new(2, 6)));
        assert_eq!(model.preferences.unwrap().quality_tier, 2);
        let (status, body) = http::cross_team().await;
        assert_eq!(status, 200);
        assert_eq!(body["routed_model_configured"], Json::Bool(true));
    }
}
